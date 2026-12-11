// SPDX-License-Identifier: AGPL-3.0-only
// A release build on Windows opens no console window beside the app (a debug build keeps it, for its output).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! BeaverMail desktop shell: accounts with their folders, a message list and a reader.
//! Accounts come from `accounts.toml` and the system credential store (see
//! `beavermail-accounts`). Mail calls run on a background runtime.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

mod actions;
mod assistant;
mod attachments;
mod body;
mod books;
mod calendars;
mod calview;
mod card;
mod commands;
mod compose;
mod diag;
mod drafts;
mod event_form;
mod filters;
mod labels;
mod library;
mod encryption;
mod original;
mod relocate;
mod reminders;
mod search_form;
mod remote;
mod screen;
mod sender;
mod tabs;
mod tasks;
mod html;
mod icons;
mod learn;
mod llm;
mod security;
mod spelling;
mod theme;
mod threads;
mod unsubscribe;
mod views;

use beavermail_accounts as store;
use beavermail_core::{Account, Filter, Density, DisplayMode, Hit, Keep, MailError, MailSender, MailSource, Mailbox, MessageBody, MessageId, MessageSummary, Progress, Role, Server, Settings, Sort, SortBy, SyncReport, Tls, ListLayout, Quota};
use beavermail_imap::ImapSource;
use beavermail_smtp::{SmtpSender, render_draft};
use beavermail_store::Store;
use beavermail_vault::{Mode, SystemStore, Vault};
use chrono::Datelike;
use eframe::egui::{self, Align, Layout, RichText, pos2, vec2};

use crate::actions::{Action, OFFLINE_CHANGES, Pending, RECOUNT_WAIT, UNDO_SECS, perform};
use crate::commands::Command;
use crate::icons::Icon;
use tokio::runtime::Runtime;

/// Result of a background mail call. Tagged with the account's serial, so answers
/// for an account that was removed meanwhile are dropped.
enum Event {
    /// The folders of an account. The flag is true when the answer came from the server.
    Mailboxes(u64, Result<Vec<Mailbox>, MailError>, bool),
    /// The folders chosen in "Folders" were written to the server as its subscriptions.
    Subscribed(u64, Result<(), MailError>),
    /// The server's folders, asked again on its own after the account went offline.
    Retried(u64, Result<Vec<Mailbox>, MailError>),
    /// The background download of an account ended.
    Downloaded(u64, Result<(), MailError>),
    /// The server says something changed in the Inbox of an account.
    Changed(u64),
    /// Search results from one account: (search number, account, hits).
    Found(u64, u64, Result<Vec<Hit>, MailError>),
    /// One sync of the selected folder finished; more history may remain.
    Synced(u64, usize, Result<SyncReport, MailError>),
    /// The filters ran on an account's Inbox: (account, the highest UID they went through when they
    /// ran on new mail, `None` for Run now, messages they matched, messages moved, what failed).
    Filtered(u64, Option<u32>, usize, usize, Option<String>),
    /// A folder's messages from the archive, with the spam checks' verdicts kept for them when its
    /// account's were not loaded yet (an Inbox where suspicious mail is held).
    Messages(u64, usize, Result<Vec<MessageSummary>, MailError>, Vec<(MessageId, screen::Screened)>),
    /// The Sent folder of the account shown, for the user's replies in its conversations: (account, folder index shown, messages).
    SentList(u64, usize, Result<Vec<MessageSummary>, MailError>),
    Body(u64, MessageId, Result<Box<Prepared>, MailError>),
    /// The text of an open message of the conversation that is not in focus.
    Unfolded(MessageId, Result<Box<Prepared>, MailError>),
    /// The text of a message to answer, read without opening it: (account, message, action, result).
    Answer(u64, MessageId, Action, Result<Box<MessageBody>, MailError>),
    /// The raw message asked for by View source.
    Source(MessageId, Result<Vec<u8>, MailError>),
    /// The checks' verdicts on the Inbox loaded as (account, folder index).
    Screened(u64, usize, Result<std::collections::HashMap<MessageId, screen::Screened>, MailError>),
    /// A write (read flag, archive, trash) finished; the UI already showed its result.
    /// The third field is the message and action, for a change that can wait for the connection.
    Done(u64, usize, Option<(MessageId, Action)>, Result<(), MailError>),
    /// A run of changes may be over: the account and how many it had confirmed.
    Recount(u64, u64),
    /// A folder was created in account `serial`, with its full name, or the server refused it.
    FolderMade(u64, Result<String, MailError>),
    /// Folder (account, old name) was renamed, to this full name, or the server refused it.
    FolderRenamed(u64, String, Result<String, MailError>),
    /// Folder (account, name) was deleted with those inside it, or the server refused it.
    FolderDeleted(u64, String, Result<(), MailError>),
    /// Message (account, id) was moved into the folders on this computer, or why not: kept there and
    /// taken off the server (`Ok`), not kept (`Err` with `false`), or kept but still on the server (`true`).
    /// A message moved from one account (or this computer) into a folder of another: (from, (to, folder index), message, whether put there but not taken away).
    MovedAcross(u64, (u64, usize), MessageId, Result<(), (MailError, bool)>),
    /// Folder (account, name) went into the trash, under this full name, or the server refused it.
    FolderTrashed(u64, String, Result<String, MailError>),
    /// A message was sent, or the server refused it: (draft id, result, why the copy in Sent could not
    /// be saved when the message itself went out). The draft is the compose window's or one in the Outbox.
    Sent(String, Result<(), MailError>, Option<String>),
    /// A change to how stored mail is protected finished.
    Vault(VaultOutcome),
    /// The bytes of an attachment, to open with another program.
    Attachment(Result<(String, Vec<u8>), MailError>),
    /// The picture of a file of the Attachments section, decoded; `None` when it could not be had.
    Thumb(library::Key, Option<egui::ColorImage>),
    /// Saving attachments through a file dialog ended: `None` when the user cancelled, else what to tell them.
    Saved(Result<Option<String>, String>),
    /// A file of contacts was picked to import (its name and text), into this address book if one was named.
    ContactsFile(Option<String>, Option<(String, String)>),
    /// What one folder on a server holds for search `seq`, added to what the archive found.
    FoundOnServer(u64, u64, Vec<Hit>),
    /// An account's server was searched to the end, or stopped.
    ServerSearched(u64, u64, Result<(), MailError>),
    /// A new place for the data folder was chosen and checked; `None` when the user cancelled.
    DataFolder(Option<Result<relocate::Plan, String>>),
    /// Files chosen in the "attach" dialog.
    Picked(Vec<std::path::PathBuf>),
    /// The ids of the drafts an account's Drafts folder has a copy of: (account serial, result).
    SavedDrafts(u64, Result<Vec<String>, MailError>),
    /// The copy of a draft on the server was stored (or not): (account serial, draft id, what the text was, result).
    DraftPushed(u64, String, u64, Result<(), MailError>),
    /// A copy of an attachment was made in the vault for a draft: (draft id, where in the vault, result).
    FileStored(String, std::path::PathBuf, Result<(), String>),
    /// A one-click unsubscribe ended: (who, result).
    Unsubscribed(String, Result<(), String>),
    /// The models the assistant's provider offers.
    AssistantModels(Result<Vec<(String, String)>, String>),
    /// What was sent to the assistant before.
    AssistantLog(Result<Vec<assistant::Entry>, String>),
    /// A request for the assistant is ready, waiting to be sent.
    AssistantReady(assistant::Prepared),
    /// The assistant answered, or could not (an empty error: the user cancelled).
    Assistant(assistant::Purpose, Result<String, String>),
    /// A dictionary for the spell check was read or downloaded: (its code, result).
    Dictionary(String, Result<Arc<beavermail_spell::Speller>, String>),
    /// A "Test connection" ended: (the form it is for, what was tested, IMAP's answer, SMTP's answer).
    Checked(Option<u64>, Box<(Account, String, String)>, Result<(), String>, Result<(), String>),
    /// A key file was picked to import for this address (`None`: the dialog was cancelled).
    KeyFile(String, Option<(String, Vec<u8>)>),
    /// A picture chosen for the card being edited, made small; `None` when none was chosen.
    ContactPhoto(Option<Result<Vec<u8>, String>>),
    /// An address book was synced: (its URL, what moved, or why not).
    ContactsSynced(String, Result<beavermail_carddav::Synced, MailError>),
    /// A calendar was synced: (its URL, how many events came, or why not).
    /// A task list made on a server, for this user.
    TaskListMade(String, Result<beavermail_carddav::Found, String>),
    /// A calendar synced, with what it takes when that was asked: (events, tasks).
    CalendarsSynced(String, Result<(beavermail_carddav::Synced, Option<(bool, bool)>), MailError>),
    /// An event was written to (or deleted from) a calendar on its server, and kept here.
    CalendarWritten(Result<(), MailError>),
    /// "Find calendars" answered.
    CalendarsFound(Result<Vec<beavermail_carddav::Found>, String>),
    /// A new password for a calendar server was checked on it: (the server, as Settings names it, result).
    CalendarLogin(String, Result<(), String>),
    /// "Find address books" answered: (URL, name) of each, or why none.
    BooksFound(Result<Vec<beavermail_carddav::Found>, String>),
    /// Everyone the user has written to, for the address fields.
    Contacts(Result<Vec<beavermail_store::Contact>, MailError>),
    /// A reminder's notification was clicked: (its event's or task's UID, the occurrence's start, a task).
    OpenReminder(String, i64, bool),
}

/// What the user pressed on an account's page in Settings.
enum PageAction {
    Remove,
    Test,
    Folders,
}

enum VaultOutcome {
    Applied(Mode, Result<(), MailError>),
    Unlocked(Result<(), MailError>),
    Reset(Result<(), MailError>),
    Recovered(Result<(), MailError>),
}

/// How long an offline account waits before its server is asked again, doubling up to the most.
/// The serial of the folders on this computer, shown as an account apart from the others.
const LOCAL_SERIAL: u64 = u64::MAX;

const RETRY_FIRST: std::time::Duration = std::time::Duration::from_secs(15);
const RETRY_MOST: std::time::Duration = std::time::Duration::from_secs(300);

/// The command palette (Ctrl+K): what is typed and which line is chosen.
#[derive(Default)]
struct Palette {
    query: String,
    at: usize,
    /// The user moved with the arrows; until then the first line that can run is chosen.
    moved: bool,
    /// Move to…: the messages to move; it lists only the folders of their account then.
    moving: Vec<MessageId>,
}

/// A line of the palette: a command, or a folder to go to or move to as (account, folder index).
#[derive(Clone)]
enum Entry {
    Run(Command),
    Folder(u64, usize),
    MoveTo(u64, usize),
    /// A saved search, by its place in the list.
    Saved(usize),
}

/// The name asked for a saved search: a new one (`index` none) or one renamed or updated, with the
/// query it keeps.
struct NamingSearch {
    index: Option<usize>,
    name: String,
    query: String,
}

/// The "Folders" dialog of an account: the folders hidden on this computer, as being ticked, and
/// the text the list is narrowed to.
struct ChoosingFolders {
    serial: u64,
    hidden: Vec<String>,
    filter: String,
    /// OK was pressed once on a server with no subscriptions: it is asked to confirm.
    confirm: bool,
}

/// "Import contacts": the cards read from a file, those already in an address book left out.
struct ImportContacts {
    file: String,
    book: String,
    cards: Vec<String>,
    skipped: usize,
}

/// What was asked of a saved search in the sidebar, by its place in the list.
#[derive(Clone, Copy)]
enum SavedAction {
    Open(usize),
    Rename(usize),
    Delete(usize),
}

/// The New folder dialog: the account, the folder it goes inside (by name; `None` at the top), the
/// name typed, whether the server is creating it, and why it refused.
struct NewFolder {
    serial: u64,
    parent: Option<String>,
    name: String,
    busy: bool,
    error: Option<String>,
    /// Rename…: the folder's full name; only its own name changes, where it is.
    renaming: Option<String>,
}

/// Messages being dragged from the list onto a folder.
struct Dragged(Vec<MessageId>);

/// Whether a search names the folder it looks in (`in:inbox`, `in:all`), over the labels under the box.
fn names_folder(query: &str) -> bool {
    query.split_whitespace().any(|w| w.len() > 3 && w.is_char_boundary(3) && w[..3].eq_ignore_ascii_case("in:"))
}

/// Where `in:` starts in a query and what follows it, while a folder name is still being typed
/// there (`in:tes`, `in:"My fo`); `None` once it is finished by a space or a closing quote.
fn typing_folder(query: &str) -> Option<(usize, &str)> {
    let at = query.char_indices().filter(|(i, _)| query.get(*i..i + 3).is_some_and(|w| w.eq_ignore_ascii_case("in:")) && query[..*i].chars().next_back().is_none_or(char::is_whitespace)).map(|(i, _)| i).next_back()?;
    let rest = &query[at + 3..];
    match rest.strip_prefix('"') {
        Some(inner) => (!inner.contains('"')).then_some((at, inner)),
        None => (!rest.contains(char::is_whitespace)).then_some((at, rest)),
    }
}

/// The query without its `in:` words, quoted ones included, then `in:"folder"`.
/// What `in:` takes for a folder: the word for a standard one ("sent", every account's), else its name.
fn in_word(role: Role, name: &str) -> Option<String> {
    match role {
        Role::Other => Some(name.to_owned()).filter(|n| !n.is_empty()),
        role => beavermail_store::ROLE_WORDS.iter().find(|(_, r)| *r == role).map(|(w, _)| (*w).to_owned()),
    }
}

fn in_folder(query: &str, folder: &str) -> String {
    let mut out = String::new();
    let mut rest = query;
    while let Some(at) = rest.char_indices().find(|(i, _)| rest.get(*i..i + 3).is_some_and(|w| w.eq_ignore_ascii_case("in:")) && rest[..*i].chars().next_back().is_none_or(char::is_whitespace)).map(|(i, _)| i) {
        out.push_str(&rest[..at]);
        let after = &rest[at + 3..];
        let end = match after.strip_prefix('"') {
            Some(inner) => inner.find('"').map_or(after.len(), |e| e + 2),
            None => after.find(char::is_whitespace).unwrap_or(after.len()),
        };
        rest = &after[end..];
    }
    out.push_str(rest);
    let words = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let folder = if folder.contains([' ', '"']) { format!("\"{folder}\"") } else { folder.to_owned() };
    format!("{words}{}in:{folder} ", if words.is_empty() { "" } else { " " })
}

/// Where a search looks, picked under the search box: the folder shown unless the user widens it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Scope {
    #[default]
    Folder,
    /// Every folder of the account shown.
    Account,
    Everywhere,
}

/// Which pane the keys act on: the list (arrows move through it) or the reader (arrows scroll it).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    List,
    Reader,
}

/// A scroll of the reader asked for from the keyboard.
#[derive(Clone, Copy)]
enum Scroll {
    /// Lines down (negative: up).
    Lines(f32),
    /// Screens down (negative: up).
    Pages(f32),
    /// To the top, or with `true` to the end.
    Edge(bool),
}

/// The one spam correction the reader offers for the open message.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Correction {
    /// Held as suspicious: let the sender back into the Inbox.
    NotSpam,
    /// From a new sender and in the Inbox: move it, and the sender's other mail, to Spam.
    Spam,
    /// In the Spam folder: back to the Inbox, sender marked as not spam.
    OutOfSpam,
}

/// What the user did in the sidebar this frame.
#[derive(Default)]
struct SidebarOutcome {
    chosen: Option<(u64, usize)>,
    /// The suspicious mail under this (account, Inbox index) was clicked.
    suspicious: Option<(u64, usize)>,
    /// "Check all mail for spam" was chosen in this (account, Inbox index)'s menu.
    recheck: Option<(u64, usize)>,
    /// "Empty Spam" or "Empty Trash" was chosen in this (account, folder index)'s menu.
    empty: Option<(u64, usize)>,
    /// "Check all mail for spam" was chosen in the menu of All inboxes or of every account's Suspicious.
    recheck_all: bool,
    /// "Empty Spam" or "Empty Trash" was chosen in the menu of every account's Spam or Trash.
    empty_all: Option<Role>,
    removed: Option<u64>,
    edit: Option<u64>,
    /// "Folders…" was chosen in this account's menu.
    folders: Option<u64>,
    add: bool,
    /// "All inboxes" was clicked.
    all: bool,
    /// Drafts, Outbox or Scheduled, on this computer, was clicked.
    local: Option<Local>,
    /// The suspicious mail of every account, under All inboxes, was clicked.
    all_suspicious: bool,
    /// The folder of this role of every account (Spam, Sent…), under All inboxes, was clicked.
    all_role: Option<Role>,
    /// Messages dropped onto (account, folder index).
    dropped: Option<(Vec<MessageId>, u64, usize)>,
    /// "New folder…" was chosen in this (account, folder index)'s menu.
    new_inside: Option<(u64, Option<usize>)>,
    /// "Rename…" or "Delete folder…" was chosen in this (account, folder index)'s menu.
    rename: Option<(u64, usize)>,
    delete: Option<(u64, usize)>,
    /// A label was clicked: its mail, searched for everywhere.
    label: Option<String>,
    saved: Option<SavedAction>,
}

/// A message as the server holds it, shown in a source tab.
struct SourceView {
    id: MessageId,
    subject: String,
    /// Its lines, once read; or why it could not be.
    lines: Option<Result<Vec<String>, String>>,
    size: usize,
    /// The find bar, while open.
    find: Option<Find>,
    select: Selection,
}

/// The text selected in a source tab, as (line, character) places: kept whatever is on screen, as
/// only the lines in sight are laid out.
#[derive(Default)]
struct Selection {
    /// Where it started; `head` is where it ends, moved by dragging or Shift+click.
    anchor: Option<(usize, usize)>,
    head: (usize, usize),
    dragging: bool,
}

impl Selection {
    fn all(lines: &[String]) -> Self {
        Self { anchor: Some((0, 0)), head: (lines.len().saturating_sub(1), lines.last().map_or(0, |l| l.chars().count())), dragging: false }
    }

    /// From its first place to its last; `None` when nothing is selected.
    fn range(&self) -> Option<((usize, usize), (usize, usize))> {
        let anchor = self.anchor?;
        (anchor != self.head).then(|| (anchor.min(self.head), anchor.max(self.head)))
    }

    /// The characters of line `line` it covers.
    fn span(&self, line: usize) -> Option<std::ops::Range<usize>> {
        let (lo, hi) = self.range()?;
        if line < lo.0 || line > hi.0 {
            return None;
        }
        Some(if line == lo.0 { lo.1 } else { 0 }..if line == hi.0 { hi.1 } else { usize::MAX })
    }

    /// The text it covers, a line break between lines.
    fn text(&self, lines: &[String]) -> String {
        let Some((lo, hi)) = self.range() else { return String::new() };
        (lo.0..=hi.0.min(lines.len().saturating_sub(1)))
            .map(|l| {
                let span = self.span(l).unwrap_or_default();
                lines[l].chars().skip(span.start).take(span.end - span.start).collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Finding text in a source tab.
#[derive(Default)]
struct Find {
    query: String,
    /// What `hits` were found for.
    searched: String,
    /// Each match as (line, start, end), in bytes of the line, in order.
    hits: Vec<(usize, usize, usize)>,
    /// The match shown.
    at: usize,
    /// Scroll to the match shown on the next frame.
    jump: bool,
    /// Put the keyboard in the field on the next frame.
    focus: bool,
}

/// Fewer matches than this are all shown; past it the count says "more than".
const MAX_HITS: usize = 10_000;

/// Where `query` occurs in `lines`, ignoring the case of ASCII letters (a source is mostly ASCII, and
/// so a match keeps the byte positions of the line it is in).
fn find_hits(lines: &[String], query: &str) -> Vec<(usize, usize, usize)> {
    let query = query.to_ascii_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let lower = line.to_ascii_lowercase();
        let mut from = 0;
        while let Some(start) = lower[from..].find(&query).map(|s| from + s) {
            hits.push((at, start, start + query.len()));
            if hits.len() >= MAX_HITS {
                return hits;
            }
            from = start + query.len();
        }
    }
    hits
}

/// The find bar of a source tab: the field, the count, previous and next. Enter goes to the next
/// match, Shift+Enter (or Shift+F3) to the one before; Esc closes. Returns true to close it.
fn find_bar(ui: &mut egui::Ui, t: &theme::Tokens, find: &mut Find, lines: &[String]) -> bool {
    let mut close = false;
    let mut step = 0isize;
    ui.horizontal(|ui| {
        let field = ui.add(sized_field(&mut find.query, 300.0).hint_text("Find in source"));
        if std::mem::take(&mut find.focus) {
            field.request_focus();
        }
        let (enter, escape, shift) = ui.input(|i| (i.key_pressed(egui::Key::Enter), i.key_pressed(egui::Key::Escape), i.modifiers.shift));
        if field.lost_focus() && escape {
            close = true;
        } else if field.lost_focus() && enter {
            step = if shift { -1 } else { 1 };
            field.request_focus();
        }
        if ui.input(|i| i.key_pressed(egui::Key::F3)) {
            step = if shift { -1 } else { 1 };
        }
        let count = match find.hits.len() {
            _ if find.query.is_empty() => String::new(),
            0 => "No matches".to_owned(),
            MAX_HITS => format!("{} of more than {MAX_HITS}", find.at + 1),
            n => format!("{} of {n}", find.at + 1),
        };
        ui.label(RichText::new(count).size(13.0).color(t.text_dim));
        let some = !find.hits.is_empty();
        if icons::button(ui, t, Icon::ChevronUp, "Previous match (Shift+Enter)", some, false).clicked() {
            step = -1;
        }
        if icons::button(ui, t, Icon::ChevronDown, "Next match (Enter)", some, false).clicked() {
            step = 1;
        }
        close |= icons::button(ui, t, Icon::X, "Close (Esc)", true, false).clicked();
    });
    if find.query != find.searched {
        find.hits = find_hits(lines, &find.query);
        find.searched = find.query.clone();
        (find.at, find.jump) = (0, true);
    } else if step != 0 && !find.hits.is_empty() {
        let n = find.hits.len() as isize;
        find.at = (find.at as isize + step).rem_euclid(n) as usize;
        find.jump = true;
    }
    close
}

/// A message of the open conversation shown open beside the tab's own: its text, once read, or why
/// it could not be.
struct Unfolded {
    id: MessageId,
    body: Option<Result<OpenBody, String>>,
}

/// What occurrences were worked out for: (first day, days, the calendars shown, version).
type CalendarKey = (chrono::NaiveDate, i64, String, u64);

/// The open message's body, already reduced to blocks for both display modes.
struct OpenBody {
    data: MessageBody,
    plain: Vec<html::Block>,
    /// `None` when the message has no HTML part.
    simplified: Option<Vec<html::Block>>,
    /// The HTML drawn as its sender styled it, made when first shown (and again for another width).
    original: Option<original::Page>,
    /// Its own pictures for the simplified view, read in the background when first shown.
    pictures: Option<OwnPictures>,
    /// The user agreed to load remote content for this message.
    remote: bool,
    /// The HTML links to images, styles or fonts on a server.
    has_remote: bool,
    /// Images that only report the message was opened: never loaded (see [`html::trackers`]).
    trackers: Vec<String>,
    /// What deserves a second look about the message, the most serious first.
    findings: Vec<screen::Finding>,
    /// Where the earlier messages it carries start, in `plain` and in `simplified` (see [`html::quoted_tail`]).
    folds: (Option<usize>, Option<usize>),
    /// "Show quoted text" was pressed.
    quoted: bool,
}

impl OpenBody {
    fn new(p: Prepared) -> Self {
        Self { data: p.data, plain: p.plain, simplified: p.simplified, original: None, pictures: None, remote: false, has_remote: p.has_remote, trackers: p.trackers, findings: p.findings, folds: p.folds, quoted: false }
    }
}

/// The pictures a message carries, decoded on a thread of their own: a photo takes long enough to
/// freeze the window.
struct OwnPictures {
    read: Arc<std::sync::OnceLock<Vec<(String, egui::ColorImage)>>>,
    ready: body::Pictures,
}

impl OwnPictures {
    fn read(ctx: &egui::Context, embedded: &[beavermail_core::Embedded]) -> Self {
        let read = Arc::new(std::sync::OnceLock::new());
        if !embedded.is_empty() {
            let (ctx, embedded, done) = (ctx.clone(), embedded.to_vec(), read.clone());
            std::thread::spawn(move || {
                let _ = done.set(embedded.iter().filter_map(|e| Some((e.cid.clone(), own_picture(&e.bytes)?))).collect());
                drop(done); // the frame asked for takes them, which needs the only handle
                ctx.request_repaint();
            });
        }
        Self { read, ready: body::Pictures::new() }
    }

    /// Those read so far, as textures.
    fn ready(&mut self, ctx: &egui::Context) -> &body::Pictures {
        if let Some(read) = Arc::get_mut(&mut self.read).and_then(std::sync::OnceLock::take) {
            self.ready = read.into_iter().map(|(cid, picture)| (cid, ctx.load_texture("own_picture", picture, egui::TextureOptions::LINEAR))).collect();
        }
        &self.ready
    }
}

/// A picture of a message ready to draw, upright and no larger than the reader needs; `None` for one
/// that does not decode.
fn own_picture(bytes: &[u8]) -> Option<egui::ColorImage> {
    use image::ImageDecoder;
    /// Twice the reader's column, for screens with two pixels per point; and what a texture can hold.
    const MAX: (u32, u32) = (1600, 8192);
    let mut decoder = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?.into_decoder().ok()?;
    let orientation = decoder.orientation().ok()?;
    let mut picture = image::DynamicImage::from_decoder(decoder).ok()?;
    picture.apply_orientation(orientation);
    if picture.width() > MAX.0 || picture.height() > MAX.1 {
        picture = picture.thumbnail(MAX.0, MAX.1);
    }
    let picture = picture.to_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied([picture.width() as usize, picture.height() as usize], picture.as_raw()))
}

/// An [`OpenBody`] without what is drawn on screen, made in the background: parsing the HTML and
/// running the sender checks take long enough to make the list stutter.
struct Prepared {
    data: MessageBody,
    plain: Vec<html::Block>,
    simplified: Option<Vec<html::Block>>,
    has_remote: bool,
    trackers: Vec<String>,
    findings: Vec<screen::Finding>,
    folds: (Option<usize>, Option<usize>),
}

impl Prepared {
    fn new(data: MessageBody, findings: Vec<screen::Finding>) -> Self {
        let plain = html::plain_blocks(&data.text);
        let simplified = data.html.as_deref().map(html::blocks);
        let has_remote = data.html.as_deref().is_some_and(html::has_remote);
        let trackers = data.html.as_deref().map(html::trackers).unwrap_or_default();
        let folds = (html::quoted_tail(&plain), simplified.as_deref().and_then(html::quoted_tail));
        Self { data, plain, simplified, has_remote, trackers, findings, folds }
    }
}

/// What the user did in the reader this frame.
#[derive(Default)]
struct ReaderOutcome {
    action: Option<(MessageId, Action)>,
    /// A link that was clicked, cleaned of tracking parameters.
    url: Option<String>,
    /// A display mode picked for one message only.
    mode: Option<(MessageId, DisplayMode)>,
    /// A display mode to remember for a sender: (address, mode).
    remember: Option<(String, DisplayMode)>,
    /// An attachment of a message to open or save: its position and what to do.
    attachment: Option<(MessageId, u32, views::ChipAction)>,
    /// "Save all" or "Save selected" was pressed on this message.
    save_many: Option<(MessageId, Vec<u32>)>,
    /// Remote content may always (or never) be loaded for this sender: (address, allowed).
    allow_sender: Option<(String, bool)>,
    /// The spam correction the user chose for the open message.
    mark: Option<Correction>,
    /// A command for all the messages picked in the list.
    bulk: Option<Action>,
    /// Move to folder… was pressed, for the open message or those picked.
    move_to: bool,
    /// Make a task (or open its task) was pressed on this message.
    task: Option<MessageId>,
    /// Unsubscribe was pressed: who sent the message, and how to leave the list.
    unsubscribe: Option<(String, unsubscribe::Method)>,
    /// Block sender was pressed on this message.
    block: Option<MessageId>,
    /// A closed message of the conversation was opened.
    unfold: Option<MessageId>,
    /// An open message of the conversation was closed.
    collapse: Option<MessageId>,
    /// "Show earlier" was pressed in the conversation.
    expand: bool,
    /// "Summarise" was pressed, or the summary closed.
    summarize: Option<bool>,
    /// Trust was pressed for this message's sender.
    trust: Option<MessageId>,
    /// The sender's name was clicked: open their card, as (address, name).
    card: Option<(String, String)>,
    /// "Try again" on a message that could not be opened.
    retry: bool,
    /// View source was chosen for this message.
    source: Option<MessageId>,
    /// A choice on the invitation a message carries.
    invite: Option<(MessageId, calview::Invite)>,
}

/// What the user did on one open message of the reader.
#[derive(Default)]
struct Said {
    answer: Option<Action>,
    collapse: bool,
    url: Option<String>,
    attachment: Option<(u32, views::ChipAction)>,
    save_many: Vec<u32>,
    mode: Option<DisplayMode>,
    remember: Option<DisplayMode>,
    allow_sender: Option<bool>,
    unsubscribe: Option<(String, unsubscribe::Method)>,
    card: Option<(String, String)>,
    mark: Option<Correction>,
    trust: bool,
    source: bool,
    invite: Option<calview::Invite>,
}

impl ReaderOutcome {
    /// Adds what was done on open message `m`.
    fn take(&mut self, m: &MessageSummary, said: Said) {
        let id = m.id;
        self.action = said.answer.map(|a| (id, a)).or(self.action.take());
        self.collapse = said.collapse.then_some(id).or(self.collapse);
        self.url = said.url.or(self.url.take());
        self.attachment = said.attachment.map(|(index, what)| (id, index, what)).or(self.attachment);
        self.save_many = (!said.save_many.is_empty()).then_some((id, said.save_many)).or(self.save_many.take());
        self.mode = said.mode.map(|mode| (id, mode)).or(self.mode);
        self.remember = said.remember.map(|mode| (m.address.clone(), mode)).or(self.remember.take());
        self.allow_sender = said.allow_sender.map(|allow| (m.address.clone(), allow)).or(self.allow_sender.take());
        self.unsubscribe = said.unsubscribe.or(self.unsubscribe.take());
        self.card = said.card.or(self.card.take());
        self.mark = said.mark.or(self.mark);
        self.trust = said.trust.then_some(id).or(self.trust);
        self.source = said.source.then_some(id).or(self.source);
        self.invite = said.invite.map(|i| (id, i)).or(self.invite.take());
    }
}

impl AccountView {
    /// The server's separator between a folder and those inside it, the same for all its folders.
    fn delimiter(&self) -> Option<char> {
        self.mailboxes.iter().find_map(|m| m.delimiter)
    }

    /// Whether folder `name` is Trash or Spam, or inside one: no place for new folders.
    fn in_trash_or_spam(&self, name: &str) -> bool {
        self.mailboxes.iter().filter(|m| matches!(m.role, Role::Trash | Role::Junk)).any(|m| m.name == name || views::is_inside(name, &m.name, m.delimiter))
    }
}

/// A message moved here, until the folder it goes to has it in the archive.
struct Moved {
    serial: u64,
    /// As it was listed, shown in the folder it goes to meanwhile.
    summary: MessageSummary,
    /// The folder it goes to; `None` when it is deleted for good.
    to: Option<String>,
    /// The server made the move: it waits only for that folder to be read again.
    confirmed: bool,
}

struct AccountView {
    /// Never reused within a run, unlike a position in the list.
    serial: u64,
    account: Account,
    /// `None` when the password could not be read; `error` says why.
    source: Option<Arc<ImapSource>>,
    sender: Option<Arc<SmtpSender>>,
    mailboxes: Vec<Mailbox>,
    error: Option<String>,
    /// Why the server could not be reached the last time it was asked; the archive is shown meanwhile.
    offline: Option<String>,
    /// The background download, shared with the status bar.
    progress: Arc<Progress>,
    /// Set to stop the Inbox watcher; `watching` says whether one is running.
    watch_stop: Arc<std::sync::atomic::AtomicBool>,
    watching: bool,
    /// Whether the server is to be asked again on its own, and after how long the next time.
    retrying: bool,
    retry_wait: std::time::Duration,
    /// The account's space on the server, as the last sync of the Inbox said; `None` without limits.
    quota: Option<Quota>,
    /// How many messages each folder held when the server last said: one whose count changes since
    /// is brought up to date in the background.
    server_totals: std::collections::HashMap<String, u32>,
}

impl AccountView {
    /// The quota when it is past the account's warning level, to be shown in the sidebar.
    fn quota_warning(&self) -> Option<Quota> {
        self.quota.filter(|q| self.account.quota_warning > 0 && q.percent() >= u64::from(self.account.quota_warning))
    }
}

/// The "Add account" form. Ports are text until submitted.
struct NewAccount {
    /// Serial of the account being edited; `None` when adding.
    editing: Option<u64>,
    name: String,
    user: String,
    /// The address mail is sent from. May stay empty when the login is itself an address.
    email: String,
    /// Empty while editing means "keep the stored password".
    password: String,
    imap_host: String,
    imap_port: String,
    imap_tls: Tls,
    /// Empty means the same host as IMAP.
    smtp_host: String,
    smtp_port: String,
    smtp_tls: Tls,
    /// The outgoing server signs in with its own user and password.
    smtp_own: bool,
    smtp_user: String,
    /// Empty while editing means "keep the stored one".
    smtp_password: String,
    save_sent: bool,
    keep: Keep,
    signature: String,
    /// See [`Account::aliases`].
    aliases: Vec<beavermail_core::Alias>,
    /// See [`Account::archive`].
    archive: String,
    archive_by_year: bool,
    /// See [`Account::quota_warning`].
    quota_warning: u8,
    /// The last "Test connection", shown while the form still says what was tested.
    check: Option<Check>,
    error: Option<String>,
    /// Focus the first field on the first frame only.
    focus_first: bool,
}

impl Default for NewAccount {
    fn default() -> Self {
        Self {
            editing: None,
            name: String::new(),
            user: String::new(),
            email: String::new(),
            password: String::new(),
            imap_host: String::new(),
            imap_port: "143".into(),
            imap_tls: Tls::StartTls,
            smtp_host: String::new(),
            smtp_port: "587".into(),
            smtp_tls: Tls::StartTls,
            smtp_own: false,
            smtp_user: String::new(),
            smtp_password: String::new(),
            save_sent: true,
            keep: Keep::default(),
            signature: String::new(),
            aliases: Vec::new(),
            archive: String::new(),
            archive_by_year: false,
            quota_warning: 90,
            check: None,
            error: None,
            focus_first: true,
        }
    }
}

/// A "Test connection": the account and password as typed when it started, and what the incoming and
/// outgoing servers answered (`None` while it runs).
struct Check {
    tested: (Account, String, String),
    answers: Option<(Result<(), String>, Result<(), String>)>,
}

impl NewAccount {
    /// The test that applies to the form as it is now; one made before a change is out of date.
    fn current_check(&self) -> Option<&Check> {
        self.check.as_ref().filter(|c| self.build().is_ok_and(|a| a == c.tested.0) && self.password == c.tested.1 && self.smtp_password == c.tested.2)
    }

    /// The form filled with an existing account's settings; the password is left empty.
    fn editing(serial: u64, account: &Account) -> Self {
        let port = |s: &Server| s.port.to_string();
        Self {
            editing: Some(serial),
            name: account.name.clone(),
            user: account.user.clone(),
            email: account.email.clone(),
            imap_host: account.imap.host.clone(),
            imap_port: port(&account.imap),
            imap_tls: account.imap.tls,
            smtp_host: if account.smtp.host == account.imap.host { String::new() } else { account.smtp.host.clone() },
            smtp_port: port(&account.smtp),
            smtp_tls: account.smtp.tls,
            smtp_own: account.smtp_user.is_some(),
            smtp_user: account.smtp_user.clone().unwrap_or_default(),
            save_sent: account.save_sent,
            keep: account.keep,
            signature: account.signature.clone(),
            aliases: account.aliases.clone(),
            archive: account.archive.clone(),
            archive_by_year: account.archive_by_year,
            quota_warning: account.quota_warning,
            focus_first: true,
            ..Self::default()
        }
    }

    /// Whether saving would change `account`: an invalid form counts as a change, so it is never dropped silently.
    fn changed(&self, account: &Account) -> bool {
        !self.password.is_empty() || !self.smtp_password.is_empty() || self.build().map_or(true, |built| built != *account)
    }

    /// Whether the required fields are filled in.
    fn ready(&self) -> bool {
        let password = self.editing.is_some() || !self.password.is_empty();
        !self.user.trim().is_empty() && !self.imap_host.trim().is_empty() && password
    }

    fn build(&self) -> Result<Account, String> {
        let port = |text: &str, what: &str| text.trim().parse().map_err(|_| format!("{what} port is not a number"));
        let (user, imap_host) = (self.user.trim(), self.imap_host.trim());
        if !self.ready() {
            return Err("user, password and IMAP host are required".into());
        }
        let email = match self.email.trim() {
            "" if user.contains('@') => user,
            "" => return Err("enter the email address to send from".into()),
            email if email.contains('@') => email,
            _ => return Err("the email address needs an @".into()),
        };
        let smtp_host = if self.smtp_host.trim().is_empty() { imap_host } else { self.smtp_host.trim() };
        let smtp_user = match self.smtp_user.trim() {
            _ if !self.smtp_own => None,
            "" => return Err("enter the user for the outgoing server".into()),
            user => Some(user.to_owned()),
        };
        let mut aliases: Vec<beavermail_core::Alias> = Vec::new();
        for alias in &self.aliases {
            let address = alias.email.trim();
            match address {
                // A row left empty is dropped; one with only a name or signature needs its address.
                "" if alias.name.trim().is_empty() && alias.signature.trim().is_empty() => continue,
                "" => return Err("enter the address of each other address".into()),
                _ if !beavermail_smtp::valid_address(address) || address.contains(['<', ' ']) => return Err(format!("{address} is not an email address")),
                _ if address.eq_ignore_ascii_case(email) => return Err(format!("{address} is already the account's address")),
                _ if aliases.iter().any(|a| a.email.eq_ignore_ascii_case(address)) => return Err(format!("{address} is listed twice")),
                _ => aliases.push(beavermail_core::Alias { name: alias.name.trim().to_owned(), email: address.to_owned(), signature: alias.signature.trim_end().to_owned() }),
            }
        }

        Ok(Account {
            name: self.name.trim().to_owned(),
            user: user.to_owned(),
            email: email.to_owned(),
            imap: Server { host: imap_host.to_owned(), port: port(&self.imap_port, "IMAP")?, tls: self.imap_tls },
            smtp: Server { host: smtp_host.to_owned(), port: port(&self.smtp_port, "SMTP")?, tls: self.smtp_tls },
            save_sent: self.save_sent,
            keep: self.keep,
            signature: self.signature.trim_end().to_owned(),
            smtp_user,
            archive: self.archive.clone(),
            archive_by_year: self.archive_by_year,
            quota_warning: self.quota_warning,
            aliases,
            hidden_folders: Vec::new(), // kept by save_account
        })
    }
}

/// Someone in the Contacts section: a card of a synced address book (with the other address books
/// that have one of its addresses, by URL), or a contact kept only here.
#[derive(Clone)]
enum Person {
    Card(beavermail_store::StoredCard, Vec<String>),
}

impl Person {
    fn name(&self) -> &str {
        match self {
            Self::Card(c, _) => &c.name,
        }
    }

    /// The name, or an address or a phone for an unnamed one.
    fn title(&self) -> String {
        match self {
            _ if !self.name().is_empty() => self.name().to_owned(),
            Self::Card(c, _) => c.emails.first().or(c.phones.first()).cloned().unwrap_or_default(),
        }
    }

    /// The row's two lines: the name, then an address or a phone and, among several address books,
    /// which one they are in (`own`, left out when one is shown) and the others that have them too.
    fn lines(&self, books: &[beavermail_core::AddressBook], own: bool) -> (String, String) {
        let reach = match self {
            Self::Card(c, _) => c.emails.first().or(c.phones.first()).cloned().unwrap_or_default(),
        };
        let mut second = if self.name().is_empty() { String::new() } else { reach };
        let mut add = |part: String| {
            if !second.is_empty() {
                second.push_str("  ·  ");
            }
            second.push_str(&part);
        };
        let name_of = |url: &str| books.iter().find(|b| b.url == url).map(|b| books::label(b, books)).unwrap_or_default();
        match self {
            Self::Card(c, also) => {
                if own && books.len() > 1 {
                    add(name_of(&c.book));
                }
                if !also.is_empty() {
                    add(format!("also in {}", also.iter().map(|u| name_of(u)).collect::<Vec<_>>().join(", ")));
                }
            }
        }
        (self.title(), second)
    }

    fn matches(&self, query: &str) -> bool {
        match self {
            Self::Card(c, _) => beavermail_store::Contact { name: c.name.clone(), address: c.emails.join(" "), folded: beavermail_store::fold(&format!("{} {} {}", c.name, c.emails.join(" "), c.phones.join(" "))) }.matches(query),
        }
    }
}

/// What is kept on this computer, every account's, shown in the list's place.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Local {
    Drafts,
    Outbox,
    Scheduled,
}

/// The parts of the app the rail at the window's left edge switches between.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Mail,
    Contacts,
    Calendar,
    Tasks,
    Attachments,
}

impl Section {
    /// Its icon, name and the command that goes there, as the rail and the tab bar show them.
    fn label(self) -> (Icon, &'static str, Command) {
        match self {
            Self::Mail => (Icon::Mail, "Mail", Command::Mail),
            Self::Calendar => (Icon::Calendar, "Calendar", Command::Calendar),
            Self::Tasks => (Icon::ListChecks, "Tasks", Command::Tasks),
            Self::Attachments => (Icon::Paperclip, "Attachments", Command::Attachments),
            Self::Contacts => (Icon::Users, "Contacts", Command::Contacts),
        }
    }

    /// Its name in the settings, for the tabs kept from one run to the next.
    fn key(self) -> &'static str {
        match self {
            Self::Mail => "mail",
            Self::Calendar => "calendar",
            Self::Tasks => "tasks",
            Self::Attachments => "attachments",
            Self::Contacts => "contacts",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        [Self::Calendar, Self::Tasks, Self::Attachments, Self::Contacts].into_iter().find(|s| s.key() == key)
    }
}

/// A message tab of the last run, opened again once its account's folders are read.
struct Restoring {
    /// Its place among the tabs.
    opened: u64,
    id: MessageId,
    source: bool,
    /// It was the tab shown.
    shown: bool,
    /// Where it is, once read from the archive: its account's key and folder.
    found: Option<(String, Hit)>,
}

/// A tab of the bar across the top: the mail, a part of the app, or a message tab (by its place in
/// `tabs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BarTab {
    Mail,
    Section(Section),
    Message(usize),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum SettingsPage {
    Appearance,
    /// The list of accounts, each opening its own page; the first one shown, as it heads the list.
    #[default]
    Accounts,
    Reading,
    Writing,
    Assistant,
    Calendars,
    Spam,
    Filters,
    Labels,
    Encryption,
    Storage,
    Troubleshooting,
    /// One account's page, by serial.
    Account(u64),
}

impl SettingsPage {
    const ALL: [Self; 12] = [Self::Accounts, Self::Appearance, Self::Reading, Self::Writing, Self::Assistant, Self::Calendars, Self::Spam, Self::Filters, Self::Labels, Self::Encryption, Self::Storage, Self::Troubleshooting];

    fn title(self) -> &'static str {
        match self {
            Self::Reading => "Reading",
            Self::Appearance => "Appearance",
            Self::Accounts => "Accounts",
            Self::Writing => "Writing",
            Self::Assistant => "Assistant",
            Self::Calendars => "Calendars",
            Self::Spam => "Suspicious mail",
            Self::Filters => "Filters",
            Self::Labels => "Labels",
            Self::Storage => "Stored mail",
            Self::Encryption => "Secure mail",
            Self::Troubleshooting => "Troubleshooting",
            Self::Account(_) => "Account",
        }
    }

    fn icon(self) -> Option<Icon> {
        match self {
            Self::Reading => Some(Icon::MailOpen),
            Self::Appearance => Some(Icon::Palette),
            Self::Accounts => Some(Icon::Users),
            Self::Writing => Some(Icon::Pencil),
            Self::Assistant => Some(Icon::Sparkles),
            Self::Calendars => Some(Icon::Calendar),
            Self::Spam => Some(Icon::Spam),
            Self::Filters => Some(Icon::Sliders),
            Self::Labels => Some(Icon::Tag),
            Self::Storage => Some(Icon::Lock),
            Self::Encryption => Some(Icon::Key),
            Self::Troubleshooting => Some(Icon::LifeBuoy),
            Self::Account(_) => None,
        }
    }

    fn about(self) -> &'static str {
        match self {
            Self::Reading => "Most unwanted mail and tracking arrives as HTML, so messages start as text.",
            Self::Appearance => "How the app looks.",
            Self::Accounts => "The mail accounts in BeaverMail. Pick one to change its servers, name and folders.",
            Self::Writing => "How messages you write are composed and sent.",
            Self::Assistant => "Drafts replies and summarises long conversations with a language model and your own key. Mail leaves only when you ask, and nothing is sent on its own.",
            Self::Calendars => "The calendars synced from a server, and the one on this computer.",
            Self::Spam => "Mail from people you know is never held. Nothing moves on the server.",
            Self::Filters => "Rules that sort new mail as it arrives: move it, star it, label it or mark it as read.",
            Self::Labels => "The labels you can put on messages, with their names and colours.",
            Self::Storage => "How downloaded messages are kept on this computer, and whether they are encrypted there.",
            Self::Encryption => "Your OpenPGP and S/MIME keys, to read encrypted mail and to send mail encrypted or signed.",
            Self::Troubleshooting => "What to send when something is slow or does not work.",
            Self::Account(_) => "",
        }
    }
}

/// The calendars offered in the event dialog: by server (this computer first), each named with its
/// server when there is more than one, so two calendars called "Calendar" can be told apart.
fn event_targets(calendars: &[beavermail_core::CalendarSource]) -> Vec<(String, String, bool)> {
    let mut sorted: Vec<&beavermail_core::CalendarSource> = calendars.iter().filter(|c| c.events).collect();
    sorted.sort_by_key(|c| (!c.is_local(), calendars::server(c)));
    let servers: std::collections::HashSet<String> = calendars.iter().map(calendars::server).collect();
    sorted
        .into_iter()
        .map(|c| {
            let name = if servers.len() > 1 && !c.is_local() { format!("{}  ·  {}", c.name, calendars::server(c)) } else { c.name.clone() };
            (c.url.clone(), name, !c.read_only)
        })
        .collect()
}

pub(crate) const FORM_WIDTH: f32 = 460.0;

/// Conversations this long offer the assistant's summary.
const SUMMARY_FROM: usize = 4;

/// Messages this long offer it too.
const SUMMARY_CHARS: usize = 1500;
const SETTINGS_WIDTH: f32 = 780.0;
const PALETTE_WIDTH: f32 = 560.0;
/// How far the toast sits above the window's bottom edge: clear of the status bar.
const TOAST_LIFT: f32 = 44.0;
const PALETTE_LIST_H: f32 = 360.0;
/// The settings sidebar, page list and accounts.
const SETTINGS_NAV: f32 = 220.0;
/// Text field width in the account form: the form minus its label column and spacing.
pub(crate) const FIELD_WIDTH: f32 = 310.0;

fn form_grid(ui: &mut egui::Ui, id: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Grid::new(id).num_columns(2).spacing([16.0, 12.0]).min_col_width(84.0).show(ui, add);
}

fn field(text: &mut String) -> egui::TextEdit<'_> {
    sized_field(text, FIELD_WIDTH)
}

/// A text field as tall as every other control; egui's default is a cramped 20px.
pub(crate) fn sized_field(text: &mut String, width: f32) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text)
        .desired_width(width)
        .min_size(vec2(width, theme::CONTROL_H))
        .margin(egui::Margin::symmetric(12, 0))
        .vertical_align(Align::Center)
}

/// The message list's scroll area, moved just enough to show row `reveal`, from what it showed last
/// frame: (offset, height).
/// `to_end`: the number of rows, to start at the last one.
fn list_area(reveal: Option<usize>, (offset, height): (f32, f32), row_h: f32, to_end: Option<usize>) -> egui::ScrollArea {
    // Named: the reader of a message tab takes the same place, and would otherwise share its scroll.
    let area = egui::ScrollArea::vertical().id_salt("message_list").auto_shrink([false, false]);
    match to_end.map(|rows| rows as f32 * row_h).or_else(|| reveal.and_then(|row| reveal_offset(row, offset, height, row_h))) {
        Some(to) => area.vertical_scroll_offset(to),
        None => area,
    }
}

/// The scroll offset that shows row `row` with the least movement, or `None` when it is in view already.
fn reveal_offset(row: usize, offset: f32, height: f32, row_h: f32) -> Option<f32> {
    let top = row as f32 * row_h;
    if top < offset {
        Some(top)
    } else if top + row_h > offset + height {
        Some(top + row_h - height)
    } else {
        None
    }
}

/// Marks the pane the keys act on after F6.
/// Where a folder opened in the sidebar is remembered, in [`Settings::folded`] beside the accounts:
/// folders start folded, the user opens those they want.
fn folder_open_key(account: &str, folder: &str) -> String {
    format!("open:{account}:{folder}")
}

/// A folder row of an account in the sidebar, drawn in from the left: a margin for the arrow of a folder
/// with others inside (one level in from the account's own), then a step per level of the folders it is in.
fn indented(ui: &mut egui::Ui, depth: usize, row: impl FnOnce(&mut egui::Ui) -> egui::Response) -> egui::Response {
    ui.horizontal(|ui| {
        ui.add_space(10.0 + 16.0 * depth as f32); // with the row's spacing, 18 points for the arrow
        row(ui)
    })
    .inner
}

fn pane_ring(ui: &egui::Ui, t: &theme::Tokens, rect: egui::Rect) {
    ui.painter().rect_stroke(rect.shrink(1.0), egui::CornerRadius::ZERO, egui::Stroke::new(2.0, t.accent), egui::StrokeKind::Inside);
}

fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.add_space(24.0);
    ui.label(RichText::new(text).size(theme::SUBTITLE).family(theme::bold()));
    ui.add_space(2.0);
}

/// One account's page in Settings. `waiting`: a sign-in for it is open in the browser.
/// `folders`: the account's folders as (name on the server, as shown), for where Archive moves mail.
/// `server`: every folder the server lists, hidden ones included, as (name, role, separator).
fn account_page(ui: &mut egui::Ui, t: &theme::Tokens, form: &mut NewAccount, folders: &[(String, String)], quota: Option<Quota>) -> Option<PageAction> {
    let mut action = None;
    let hint = |ui: &mut egui::Ui, text: &str| ui.label(RichText::new(text).size(13.0).color(t.text_dim));
    form_grid(ui, "account_identity", |ui| {
        ui.label("Your name");
        ui.add(field(&mut form.name).hint_text("What recipients see beside your address"));
        ui.end_row();
        ui.label("Email");
        ui.add(field(&mut form.email).hint_text("Address mail is sent from"));
        ui.end_row();
    });

    section_title(ui, "Signature");
    ui.add(egui::TextEdit::multiline(&mut form.signature).id_salt("signature").desired_rows(4).desired_width(f32::INFINITY).margin(egui::Margin::same(12)));
    hint(ui, "Added under new messages, replies and forwards. Leave empty for none.");

    section_title(ui, "Other addresses");
    hint(ui, "Aliases this account sends from: offered in From, and used to answer mail written to them. The server must allow them (in Gmail: Send mail as), or it refuses the message or sends it from the main address.");
    let mut remove = None;
    for (i, alias) in form.aliases.iter_mut().enumerate() {
        ui.add_space(8.0);
        ui.push_id(("alias", i), |ui| {
            ui.horizontal(|ui| {
                let width = (ui.available_width() - theme::CONTROL_H - 2.0 * ui.spacing().item_spacing.x) / 2.0;
                ui.add(sized_field(&mut alias.name, width).hint_text("Name (empty: your name)"));
                ui.add(sized_field(&mut alias.email, width).hint_text("name@example.org"));
                if icons::button(ui, t, Icon::X, "Remove this address", true, false).clicked() {
                    remove = Some(i);
                }
            });
            ui.add(egui::TextEdit::multiline(&mut alias.signature).hint_text("Signature (empty: the account's)").desired_rows(2).desired_width(f32::INFINITY).margin(egui::Margin::same(12)));
        });
    }
    if let Some(i) = remove {
        form.aliases.remove(i);
    }
    if filters::add(ui, t, "Add address") {
        form.aliases.push(beavermail_core::Alias::default());
    }

    section_title(ui, "Sync");
    form_grid(ui, "account_sync", |ui| {
        ui.label("Keep offline");
        let label = |k: Keep| match k {
            Keep::All => "Everything",
            Keep::Year => "Last 12 months",
            Keep::Month => "Last 30 days",
            Keep::Opened => "Only messages I open",
        };
        egui::ComboBox::from_id_salt("keep").width(FIELD_WIDTH).selected_text(label(form.keep)).show_ui(ui, |ui| {
            for keep in [Keep::All, Keep::Year, Keep::Month, Keep::Opened] {
                ui.selectable_value(&mut form.keep, keep, label(keep));
            }
        });
        ui.end_row();
    });
    views::switch_row(ui, t, &mut form.save_sent, "Keep a copy of sent messages in Sent", "Turn off for providers that already do it, such as Gmail and Microsoft 365.");

    // A new account has no folders listed yet: its archive is chosen once it is connected.
    if !folders.is_empty() {
        section_title(ui, "Archive");
        form_grid(ui, "account_archive", |ui| {
            ui.label("Move to");
            let server = "The server's archive folder";
            let shown = folders.iter().find(|(name, _)| *name == form.archive).map_or(server, |(_, title)| title.as_str());
            egui::ComboBox::from_id_salt("archive").width(FIELD_WIDTH).selected_text(shown).show_ui(ui, |ui| {
                ui.selectable_value(&mut form.archive, String::new(), server);
                for (name, title) in folders {
                    ui.selectable_value(&mut form.archive, name.clone(), title);
                }
            });
            ui.end_row();
        });
        views::switch_row(ui, t, &mut form.archive_by_year, "A folder for each year", "Inside it, by each message's date: 2026, 2025… Made the first time one is needed.");
    }

    // A new account has no folders listed yet.
    if form.editing.is_some() {
        section_title(ui, "Folders");
        hint(ui, "Choose the folders shown and downloaded here: the server's subscriptions, shared with other apps. The others stay on the server.");
        ui.add_space(4.0);
        if ui.button("Folders…").clicked() {
            action = Some(PageAction::Folders);
        }
    }

    // Only where the server sets limits and says so.
    if let Some(quota) = quota {
        section_title(ui, "Server storage");
        if let Some((used, limit)) = quota.storage {
            let fraction = used as f32 / limit.max(1) as f32;
            let fill = if form.quota_warning > 0 && quota.percent() >= u64::from(form.quota_warning) { t.danger } else { t.accent };
            ui.add(egui::ProgressBar::new(fraction.min(1.0)).desired_width(FORM_WIDTH).desired_height(8.0).corner_radius(4.0).fill(fill));
            hint(ui, &format!("{} of {} used ({}%)", attachments::human_size(used * 1024), attachments::human_size(limit * 1024), used.saturating_mul(100) / limit.max(1)));
        }
        if let Some((used, limit)) = quota.messages {
            hint(ui, &format!("{used} of {limit} messages"));
        }
        ui.add_space(4.0);
        form_grid(ui, "account_quota", |ui| {
            ui.label("Warn when");
            let label = |p: u8| if p == 0 { "Never".to_owned() } else { format!("{p}% full") };
            egui::ComboBox::from_id_salt("quota_warning").width(FIELD_WIDTH).selected_text(label(form.quota_warning)).show_ui(ui, |ui| {
                for p in [80, 90, 95, 0] {
                    ui.selectable_value(&mut form.quota_warning, p, label(p));
                }
            });
            ui.end_row();
        });
        hint(ui, "A full mailbox refuses new mail and copies to Sent, Drafts and Trash.");
    }

    section_title(ui, "Connection");
    hint(ui, "Saving a change here reconnects the account. A different user or server downloads its mail again.");
    ui.add_space(4.0);
    form_grid(ui, "account_login", |ui| login_rows(ui, form));
    server_sections(ui, t, form);
    ui.add_space(8.0);
    if check_rows(ui, t, form) {
        action = Some(PageAction::Test);
    }

    section_title(ui, "Remove account");
    hint(ui, "Deletes the mail downloaded to this computer and the saved password. Nothing changes on the server.");
    ui.add_space(4.0);
    let remove = egui::Button::new(RichText::new("Remove account…").color(t.danger)).stroke(egui::Stroke::new(1.0, t.danger));
    if ui.add(remove).clicked() {
        action = Some(PageAction::Remove);
    }
    ui.add_space(8.0);
    action
}

/// Everyone in the Contacts section: the address books' cards, and the contacts kept only here (those
/// no card has), by name.
fn people(archive: &Store) -> Vec<Person> {
    let cards = archive.address_book().unwrap_or_default();
    // Each address, with the address books that have it: someone in two of them shows in both, marked.
    let mut held: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
    for card in &cards {
        for email in &card.emails {
            let books = held.entry(email.as_str()).or_default();
            if !books.contains(&card.book.as_str()) {
                books.push(&card.book);
            }
        }
    }
    let also = |card: &beavermail_store::StoredCard| -> Vec<String> {
        let mut others: Vec<String> = card.emails.iter().flat_map(|e| held[e.as_str()].iter()).filter(|b| **b != card.book).map(|b| b.to_string()).collect();
        others.dedup();
        others
    };
    let mut all: Vec<Person> = cards.iter().map(|c| Person::Card(c.clone(), also(c))).collect();
    all.sort_by_key(|p| p.title().to_lowercase());
    all
}

/// The contacts saved on this computer before it had an address book, made cards of the one here;
/// one an address book already has stays as it was, as its card is what shows.
fn move_saved_contacts(archive: &Store) -> Result<(), MailError> {
    use beavermail_core::AddressBook;
    for contact in archive.saved_contacts()? {
        if archive.card_with_email(&contact.address)?.is_some() {
            continue;
        }
        let notes = archive.contact_card(&contact.address)?.map(|c| c.notes).unwrap_or_default();
        let uid = beavermail_carddav::new_uid();
        let text = beavermail_carddav::vcard::new_card(&uid, &contact.name, std::slice::from_ref(&contact.address), &notes);
        archive.add_card(AddressBook::LOCAL, &beavermail_carddav::new_href(AddressBook::LOCAL, &uid), &text, &beavermail_carddav::fields(&text))?;
        archive.unsave_contact(&contact.address)?;
    }
    Ok(())
}

/// A key file read as an OpenPGP key, or (`certificate`) an S/MIME `.p12`, unlocked with `password`.
fn import_file(file: &[u8], certificate: bool, password: Option<&str>) -> Result<Vec<u8>, beavermail_crypto::ImportError> {
    if certificate { beavermail_crypto::import_certificate(file, password) } else { beavermail_crypto::import(file, password) }
}

/// Why a key file could not be used, for the user.
fn import_error(e: &beavermail_crypto::ImportError) -> &'static str {
    match e {
        beavermail_crypto::ImportError::NotASecretKey => "This file has no secret key: it may be someone's public key, or not a key at all.",
        beavermail_crypto::ImportError::NeedsPassword => "This key is protected: it needs its password.",
        beavermail_crypto::ImportError::WrongPassword => "That password does not open this key.",
    }
}

/// The mark for what was typed in "Add a trusted sender": an address, or `@domain` for its whole
/// organisation (`@mail.shop.example` trusts `@shop.example`, as marks from messages do); `None` if it
/// is neither.
fn trusted_key(text: &str) -> Option<String> {
    let text = text.trim().to_lowercase();
    let (user, domain) = text.split_once('@')?;
    if !domain.contains('.') || domain.starts_with('.') || domain.ends_with('.') || domain.contains(char::is_whitespace) || user.contains(char::is_whitespace) {
        return None;
    }
    Some(if user.is_empty() { format!("@{}", sender::registrable(domain)) } else { text })
}

/// "Test connection" and, once it ran for the form as it is, what each server answered.
fn check_rows(ui: &mut egui::Ui, t: &theme::Tokens, form: &NewAccount) -> bool {
    let testing = form.current_check().is_some_and(|c| c.answers.is_none());
    let pressed = ui.add_enabled(form.ready() && !testing, egui::Button::new("Test connection")).on_hover_text("Sign in to both servers now, to find a mistake before saving").clicked();
    match form.current_check().map(|c| &c.answers) {
        Some(None) => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Signing in to both servers…").color(t.text_dim));
            });
        }
        Some(Some((imap, smtp))) => {
            for (what, answer) in [("Incoming mail (IMAP)", imap), ("Outgoing mail (SMTP)", smtp)] {
                let (text, color) = match answer {
                    Ok(()) => (format!("{what}: signed in"), t.accent),
                    Err(why) => (format!("{what}: {why}"), t.danger),
                };
                ui.add(egui::Label::new(RichText::new(text).size(13.0).color(color)).wrap());
            }
        }
        None => {}
    }
    pressed
}

/// User and password, as rows of the caller's form grid.
fn login_rows(ui: &mut egui::Ui, form: &mut NewAccount) {
    ui.label("User");
    ui.add(field(&mut form.user).hint_text("Login name, often the same address"));
    ui.end_row();
    ui.label("Password");
    let hint = if form.editing.is_some() { "Leave empty to keep the current one" } else { "" };
    ui.add(field(&mut form.password).password(true).hint_text(hint));
    ui.end_row();
}

/// The incoming and outgoing servers, each under its own title.
fn server_sections(ui: &mut egui::Ui, t: &theme::Tokens, form: &mut NewAccount) {
    for (title, id, host, port, tls, hint) in [
        ("Incoming mail (IMAP)", "imap", &mut form.imap_host, &mut form.imap_port, &mut form.imap_tls, "imap.example.com"),
        ("Outgoing mail (SMTP)", "smtp", &mut form.smtp_host, &mut form.smtp_port, &mut form.smtp_tls, "Same as IMAP"),
    ] {
        ui.add_space(8.0);
        ui.label(RichText::new(title).family(theme::bold()));
        form_grid(ui, &format!("{id}_form"), |ui| {
            ui.label("Server");
            ui.add(field(host).hint_text(hint));
            ui.end_row();
            ui.label("Port");
            ui.horizontal(|ui| {
                ui.add(sized_field(port, 72.0));
                tls_picker(ui, &format!("{id}_tls"), tls);
            });
            ui.end_row();
        });
    }
    smtp_login(ui, t, form);
}

/// The outgoing server's own login, under its section, when it is not the incoming one's.
fn smtp_login(ui: &mut egui::Ui, t: &theme::Tokens, form: &mut NewAccount) {
    ui.add_space(4.0);
    views::switch_row(ui, t, &mut form.smtp_own, "Different user and password for sending", "For servers that send with a login of their own.");
    if form.smtp_own {
        ui.add_space(4.0);
        form_grid(ui, "smtp_login", |ui| {
            ui.label("User");
            ui.add(field(&mut form.smtp_user).hint_text("Login for the outgoing server"));
            ui.end_row();
            ui.label("Password");
            let hint = if form.editing.is_some() { "Leave empty to keep the current one" } else { "" };
            ui.add(field(&mut form.smtp_password).password(true).hint_text(hint));
            ui.end_row();
        });
    }
}

fn tls_picker(ui: &mut egui::Ui, id: &str, tls: &mut Tls) {
    let label = |t: Tls| match t {
        Tls::StartTls => "STARTTLS",
        Tls::Tls => "TLS",
        Tls::None => "None (insecure)",
    };
    egui::ComboBox::from_id_salt(id).selected_text(label(*tls)).show_ui(ui, |ui| {
        for t in [Tls::StartTls, Tls::Tls, Tls::None] {
            ui.selectable_value(tls, t, label(t));
        }
    });
}

struct BeaverApp {
    runtime: Runtime,
    ctx: egui::Context,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    accounts: Vec<AccountView>,
    /// Messages on their way into the folders on this computer.
    moving_across: usize,
    /// The folders on this computer: an account without a server, kept out of `accounts` so what goes
    /// over every account (All inboxes, sending, filters, settings) leaves it out. `None` only while
    /// the app is being made.
    here: Option<AccountView>,
    next_serial: u64,
    /// Selected folder: account serial and index in that account's mailboxes.
    selected: Option<(u64, usize)>,
    messages: Vec<MessageSummary>,
    message: Option<MessageId>,
    body: Option<OpenBody>,
    error: Option<String>,
    form: Option<NewAccount>,
    /// A message waiting for the user to confirm erasing it for good.
    /// Messages to erase for good from the Trash, until the user confirms; empty when not asking.
    confirm_erase: Vec<MessageId>,
    /// The messages in `confirm_erase` are not in Trash: the mailbox is full and Trash refused them.
    erase_full: bool,
    /// Messages Trash refused because the mailbox is full, offered for good deletion beside `error`.
    full_trash: Vec<MessageId>,
    /// Messages picked in the list with Ctrl+click, Shift+click or Ctrl+A, the first being where a
    /// Shift+click range starts; commands apply to all of them once there are two or more.
    picked: Vec<MessageId>,
    /// "Move all to Spam" was pressed in the suspicious view; waiting for the user to confirm.
    confirm_spam: bool,
    /// The Spam or Trash folder (account, index) the user asked to empty, until they confirm.
    confirm_empty: Vec<(u64, usize)>,
    /// Text of the search box; filters the loaded messages by sender and subject.
    query: String,
    /// Where the search looks; back to the folder shown when the box is emptied.
    search_scope: Scope,
    /// The query the results below belong to, which search they are, and what was found: (account, hit).
    searched: String,
    search_seq: u64,
    hits_seq: u64,
    hits: Vec<(u64, Hit)>,
    /// The search options form while it is open; see [`search_form`].
    search_fields: search_form::Fields,
    search_options: bool,
    /// The search the server was asked for too, and the accounts still searching it, folder by folder.
    server_seq: u64,
    server_progress: Vec<(u64, Arc<Progress>)>,
    focus_search: bool,
    compose: Option<compose::Compose>,
    /// Drafts on this computer, not queued to send, every account's, with the account they go from.
    drafts: Vec<(u64, drafts::DraftData)>,
    /// Why the last attempt to keep a draft on the server failed; shown in the status bar until one works.
    draft_error: Option<String>,
    /// A compose window with text in it is being closed; waiting for the user to confirm.
    confirm_discard: bool,
    /// That question was asked because the app is closing: the answer closes it, unless it is Keep editing.
    quitting: bool,
    /// Short confirmation ("Message sent") and when it was shown.
    notice: Option<(String, std::time::Instant)>,
    settings: Settings,
    /// The local mail archive every account reads from first.
    archive: Arc<Store>,
    /// The encrypted message files.
    vault: Arc<Vault>,
    /// Syncs in flight; the list shows a spinner while it is not zero.
    syncing: u32,
    show_settings: bool,
    settings_page: SettingsPage,
    /// The account page being edited in Settings; nothing is saved until Save changes.
    account_edit: Option<NewAccount>,
    /// What the window shows, as picked in the rail at its left edge.
    section: Section,
    /// Settings > Secure mail's dialogs.
    key_dialogs: encryption::Dialogs,
    /// The user's own keys and certificates, by their place in the vault, read when first asked for.
    key_files: std::collections::HashMap<std::path::PathBuf, Option<Vec<u8>>>,
    /// Whether the open message can be encrypted, for which sender and recipients (a hash of them).
    encryption_checked: Option<(u64, Result<(), String>)>,
    /// A person's card, open over everything else.
    card: Option<card::Card>,
    /// The message whose text could not be loaded, and why: shown in the reader in place of a spinner.
    body_failed: Option<(MessageId, String)>,
    /// The card open in the Contacts section.
    contact_pane: Option<card::Card>,
    /// The address books (by URL) whose sync runs now, and when all were last synced.
    contacts_syncing: std::collections::HashSet<String>,
    /// The "Add address book" dialog, and the address book waiting for "Stop syncing" to be confirmed.
    add_book: Option<books::AddBook>,
    confirm_book_remove: Option<String>,
    contacts_synced: Option<std::time::Instant>,
    /// The saved contacts for the Contacts section, read when it is drawn after a change.
    address_book: Option<Vec<Person>>,
    /// The address book whose contacts the Contacts section shows (by URL); `None` for all of them.
    contacts_shown: Option<String>,
    /// The photos of the cards shown in the Contacts list (by card id), read as their rows come into
    /// view; read again with the list.
    contact_photos: std::collections::HashMap<i64, Option<egui::TextureHandle>>,
    /// The Attachments section: the files listed, what is picked and searched, the pictures read.
    library: library::Library,
    /// The address-book card waiting for the user to confirm deleting it everywhere.
    confirm_card_delete: Option<i64>,
    /// After an address book's first sync: (its URL, the contacts kept only here, each ticked or not).
    /// What is typed in the Contacts section's search, and the "New contact" dialog: (address, name).
    contact_query: String,
    new_contact: Option<(String, String)>,
    importing: Option<ImportContacts>,
    new_folder: Option<NewFolder>,
    /// The "Save search" or "Rename" dialog of a saved search.
    naming_search: Option<NamingSearch>,
    choosing_folders: Option<ChoosingFolders>,
    /// The saved search last opened, by name, while its search is shown: Save offers to update it.
    search_opened: Option<String>,
    /// Delete folder… asked for (account, folder name); waiting for the user to confirm. With why the
    /// server refused it in the trash, when it did: then it can only be deleted for good.
    confirm_folder_delete: Option<(u64, String, Option<String>)>,
    /// Everyone written to, to suggest in a message's address fields; read again for each new message.
    contacts: Arc<Vec<beavermail_store::Contact>>,
    /// Where the user asked to go from an account page with unsaved changes (`None`: close Settings),
    /// until they choose to discard them.
    settings_leave: Option<Option<SettingsPage>>,
    /// The account the user asked to remove, until they confirm.
    confirm_remove: Option<u64>,
    /// Unsubscribe was pressed (who, how), until the user confirms.
    confirm_unsubscribe: Option<(String, unsubscribe::Method)>,
    /// The assistant's settings page, and the request waiting for the user's yes.
    assistant: assistant::State,
    /// The summary of a conversation, by one of its messages; `None` inside while it is being written.
    summary: Option<(MessageId, Option<Result<String, String>>)>,
    /// Block sender was pressed on this message, until the user confirms.
    confirm_block: Option<MessageId>,
    /// The source tab shown, or the last one.
    source_view: Option<SourceView>,
    /// The command palette, while open.
    palette: Option<Palette>,
    /// The last Archive or Move to Trash, until it goes to the server.
    pending: Option<Pending>,
    /// Outbox messages being sent now: (account, the draft).
    outbox_sending: std::collections::HashMap<String, (u64, drafts::DraftData)>,
    /// Messages waiting in the Outbox to go as soon as they can, every account's.
    outbox: Vec<(u64, drafts::DraftData)>,
    /// Messages to send later, every account's, with the account they go from.
    scheduled: Vec<(u64, drafts::DraftData)>,
    /// The list shows a place on this computer instead of a folder.
    local: Option<Local>,
    /// The user chose to work offline: nothing goes to the network until they go online again. Not
    /// remembered, so a restart is online and the app is never offline without the user knowing.
    work_offline: bool,
    /// Changes made while the server could not be reached, made when it answers: (account, folder
    /// index, message, action). Kept in the vault too (see [`Self::save_offline`]), so closing the app
    /// does not drop them.
    offline_changes: Vec<(u64, usize, MessageId, Action)>,
    /// Changes sent to the server and not answered yet, as in `offline_changes`; closing waits for them.
    in_flight: Vec<(u64, usize, MessageId, Action)>,
    /// Messages moved here and not in the archive of the folder they go to yet: listed there meanwhile,
    /// and counted (see [`Self::with_unconfirmed`]).
    moved: std::collections::HashMap<MessageId, Moved>,
    /// Folders being emptied, as (account, name): empty here whatever the server still counts.
    emptying: std::collections::HashSet<(u64, String)>,
    /// Each account's changes confirmed so far, so only the last of a run asks for the counts.
    confirmed: std::collections::HashMap<u64, u64>,
    /// The window was closed with changes in flight: it closes once they are answered.
    closing: bool,
    /// The pane F6 moved the keys to; `None` until then, and again after a click in the list.
    pane: Option<Pane>,
    /// A scroll of the reader asked for from the keyboard, done when it is next drawn.
    reader_scroll: Option<Scroll>,
    /// The Inbox of every account is shown together (or their Spam, see `unified_role`); `selected` is
    /// then `None`.
    unified: bool,
    /// Which folder of every account `unified` shows: the Inbox or Spam.
    unified_role: Role,
    /// The account each listed message (and each Sent one) comes from.
    origin: std::collections::HashMap<MessageId, u64>,
    /// The Sent folder of the account shown, or of every account (empty when Sent itself is shown).
    sent: Vec<MessageSummary>,
    /// The conversations of the folder shown, worked out again when it changes.
    conversations: threads::Conversations,
    /// The reader shows every message of the open conversation, not only the latest few.
    whole_conversation: bool,
    /// The Calendar section: its view, the day it is around, and the month on its left.
    calendar_view: calview::View,
    calendar_day: chrono::NaiveDate,
    calendar_month: chrono::NaiveDate,
    /// Occurrences worked out for a range, by (first day, days, the calendars shown, version), the
    /// latest few; the version moves on when events or calendars change.
    calendar_cache: Vec<(CalendarKey, Arc<Vec<calview::Item>>)>,
    calendar_version: u64,
    /// The event whose details are open.
    calendar_open: Option<calview::Item>,
    /// Where the event opened is drawn, for its details beside it; none when opened from elsewhere.
    calendar_anchor: Option<egui::Rect>,
    /// The week view scrolls to the morning when it next shows a week.
    calendar_morning: bool,
    add_calendar: Option<books::AddBook>,
    calendars_syncing: std::collections::HashSet<String>,
    /// Stop syncing was asked for these calendars (by URL), until confirmed.
    confirm_calendar_remove: Option<Vec<String>>,
    /// Passwords being changed on the Calendars page of Settings, by server.
    calendar_logins: std::collections::HashMap<String, calendars::Login>,
    /// The dialog to add or change an event, while open.
    event_form: Option<event_form::EventForm>,
    /// The Tasks section: what it shows, and what it keeps between frames.
    task_filter: tasks::Filter,
    task_open: Option<i64>,
    task_edit: tasks::Editing,
    task_list: tasks::ListState,
    /// Tasks just ticked done, still shown struck through until then.
    task_ticked: std::collections::HashMap<i64, std::time::Instant>,
    /// Tasks whose subtasks are folded away, by `UID`.
    task_folded: std::collections::HashSet<String>,
    /// The tasks of every list, read once per calendar version.
    task_cache: Option<(u64, Arc<Vec<tasks::Shown>>)>,
    /// When to look for reminders next (Unix seconds), and the calendar version they were found in.
    reminders_next: i64,
    reminders_version: Option<u64>,
    /// The events with reminders, of every calendar, read once per calendar version.
    alarmed: Option<(u64, Arc<Vec<Vec<beavermail_carddav::ical::Event>>>)>,
    /// How many tasks are due today or overdue, for the rail: (calendar version, day, count).
    task_due: Option<(u64, chrono::NaiveDate, u32)>,
    /// Tasks deleted, gone for real when the Undo time is over: (their ids, then, what the toast says).
    task_deleting: Option<(Vec<i64>, std::time::Instant, String)>,
    /// Asking before deleting tasks: (their ids, what the question says).
    confirm_task_delete: Option<(Vec<i64>, String)>,
    /// The dialog to make a task list, while open.
    new_task_list: Option<tasks::NewList>,
    /// Tasks moved to another list: (the copy there, the task left here until the copy is on the server).
    task_moves: Vec<(i64, i64)>,
    /// Lists changed while they were syncing: synced again once that sync is over.
    tasks_resync: std::collections::HashSet<String>,
    /// The dialog to make a task of a message, while open.
    task_from: Option<tasks::FromMessage>,
    /// A message opened in a tab from another section (a task, a contact): closing that tab goes back there.
    return_to: Option<(MessageId, Section)>,
    /// The Message-IDs of the messages made tasks, read once per calendar version.
    task_message_ids: Option<(u64, Arc<std::collections::HashSet<String>>)>,
    /// Asking whether to delete the event with this UID.
    confirm_event_delete: Option<String>,
    /// Other messages of the open conversation shown open in the reader, beside the tab's own
    /// (`message`), in the order they were opened.
    unfolded: Vec<Unfolded>,
    /// The tab's own message is closed in its conversation.
    folded_anchor: bool,
    /// The message last asked for in the reader, so a load it no longer wants stops early.
    wanted: Arc<std::sync::atomic::AtomicU64>,
    /// A list row to bring into view after the keyboard moved to it.
    list_reveal: Option<usize>,
    /// The list starts at its end the next time it has rows: oldest first, the newest are at the bottom.
    list_to_end: bool,
    /// The messages of a right-click menu, while its command runs: they, not the open one, are acted on.
    menu_targets: Option<Vec<MessageId>>,
    /// Opened, and brought into view, once its folder's list has come (Open in its folder).
    open_when_listed: Option<MessageId>,
    /// The folder shown is brought into view in the sidebar, its account unfolded, once drawn.
    reveal_folder: bool,
    /// What the list showed last frame: (scroll offset, height).
    list_view: (f32, f32),
    /// Asking whether to forget the senders and messages marked as spam or not spam.
    confirm_forget_marks: bool,
    known: KnownCache,
    /// When the last message was asked for, to tell paging through the list from a single opening.
    last_asked: Option<std::time::Instant>,
    /// The list shown, as places in `messages` in its order, and the hash it was worked out under; see [`Self::visible`].
    visible_order: std::cell::RefCell<Option<(u64, Vec<usize>)>>,
    /// The new place chosen for the data folder: a move to confirm, or why it cannot go there.
    data_move: Option<Result<relocate::Plan, String>>,
    /// A place for the data folder is being chosen or checked.
    data_checking: bool,
    /// What is typed in "Add a trusted sender".
    trust_input: String,
    /// What is typed to find a sender marked as spam, in Settings.
    spam_query: String,
    /// The compose field last typed in: Esc takes the focus away, and Keep editing gives it back.
    compose_focus: Option<egui::Id>,
    refocus: u8,
    /// The user paused the background downloads.
    downloads_paused: bool,
    /// An attachment that runs code, waiting for the user to say yes to opening it.
    confirm_open: Option<(MessageId, u32, String)>,
    /// Attachments ticked in the reader, to save together.
    attach_selected: std::collections::BTreeSet<(u64, u32)>,
    /// Where private copies of opened attachments go; emptied at start and exit.
    open_dir: std::path::PathBuf,
    /// The spell check's dictionaries.
    dictionaries: spelling::Dictionaries,
    /// Settings and prompt state for the stored-mail protection.
    security: security::Form,
    /// A mode change rewriting files in the background.
    vault_job: Option<Arc<security::Job>>,
    /// The unlock prompt was dismissed for this run.
    unlock_skipped: bool,
    /// An unlock or reset is running.
    unlocking: bool,
    /// Display mode chosen for the open message only; forgotten when another is opened.
    view_modes: std::collections::HashMap<MessageId, DisplayMode>,
    /// Open messages: the reading pane's and those in tabs; the one shown is `message`.
    tabs: Vec<tabs::Tab>,
    /// The parts of the app open in a tab of their own, each with when it got it.
    section_tabs: Vec<(Section, u64)>,
    /// Counts the tabs opened, to keep them in that order.
    tab_seq: u64,
    /// Message tabs of the last run still to open again.
    restoring: Vec<Restoring>,
    /// A message tab fills the window, rather than the mail (folders, list and reading pane).
    in_tab: bool,
    /// Where the checks put each message of the Inbox being shown; empty until they have run.
    screening: std::collections::HashMap<MessageId, screen::Screened>,
    /// The selected account's suspicious mail is shown instead of its Inbox (in All inboxes, every account's).
    show_suspicious: bool,
    /// How much mail each account (by serial) held as suspicious when its Inbox was last checked, so
    /// the count shows while another folder is open.
    /// (held, of which unread): the unread ones are taken off the Inbox's unread count.
    held_counts: std::collections::HashMap<u64, (u32, u32)>,
    /// The spam checks are running over the Inbox being shown.
    checking: bool,
    /// The first frame, and the first list, were timed in the diagnostic log.
    first_frame_logged: bool,
    first_list_logged: bool,
    /// The account whose filters Settings › Filters shows, by key.
    filter_account: String,
    /// The filter being made or changed: (its place in the settings, `None` for a new one; the filter).
    filter_edit: Option<(Option<usize>, Filter)>,
    /// The filter Run now is applying, by its place in the settings.
    running_filter: Option<usize>,
    /// Accounts whose filters are running, so a sync meanwhile does not start them twice.
    filtering: std::collections::HashSet<u64>,
}

impl BeaverApp {
    fn new(ctx: egui::Context) -> Self {
        let (tx, rx) = channel();
        let began = std::time::Instant::now();
        let (vault, vault_error) = match store::data_dir().and_then(|dir| Vault::open(&dir, Box::new(SystemStore)).map_err(|e| e.to_string())) {
            Ok(vault) => (vault, None),
            // Never a plain-text fallback: without the key, messages are kept in memory only.
            Err(e) => (Vault::in_memory(), Some(format!("Downloaded messages cannot be stored safely: {e}"))),
        };
        // The index is encrypted with a key derived from the vault's, so it follows the same setting.
        let opened = store::archive_path().and_then(|path| {
            let store = if vault.is_locked() { Store::locked(&path) } else { Store::open(&path, vault.derived_key("index").as_deref()) };
            store.map_err(|e| e.to_string())
        });
        let vault_opened = began.elapsed();
        let (archive, archive_error) = match opened {
            Ok(archive) => (archive, None),
            // Without a usable file the app still works, but nothing is kept between runs.
            Err(e) => (Store::in_memory().expect("in-memory archive"), Some(format!("The local mail archive is unavailable: {e}"))),
        };
        let mut app = Self {
            runtime: Runtime::new().expect("tokio runtime"),
            ctx,
            tx,
            rx,
            accounts: Vec::new(),
            moving_across: 0,
            here: None,
            next_serial: 0,
            selected: None,
            messages: Vec::new(),
            message: None,
            body: None,
            error: None,
            form: None,
            confirm_erase: Vec::new(),
            erase_full: false,
            full_trash: Vec::new(),
            picked: Vec::new(),
            confirm_spam: false,
            confirm_empty: Vec::new(),
            query: String::new(),
            search_scope: Scope::Folder,
            searched: String::new(),
            search_seq: 0,
            hits_seq: 0,
            hits: Vec::new(),
            server_seq: 0,
            server_progress: Vec::new(),
            search_fields: search_form::Fields::default(),
            search_options: false,
            focus_search: false,
            compose: None,
            drafts: Vec::new(),
            draft_error: None,
            confirm_discard: false,
            quitting: false,
            notice: None,
            settings: Settings::default(),
            archive: Arc::new(archive),
            vault: Arc::new(vault),
            syncing: 0,
            show_settings: false,
            settings_page: SettingsPage::default(),
            account_edit: None,
            contacts: Default::default(),
            section: Section::Mail,
            key_dialogs: Default::default(),
            key_files: Default::default(),
            encryption_checked: None,
            card: None,
            contact_pane: None,
            add_book: None,
            confirm_book_remove: None,
            contacts_syncing: Default::default(),
            contacts_synced: None,
            body_failed: None,
            address_book: None,
            contacts_shown: None,
            contact_photos: std::collections::HashMap::new(),
            library: library::Library::default(),
            confirm_card_delete: None,
            contact_query: String::new(),
            new_contact: None,
            importing: None,
            new_folder: None,
            naming_search: None,
            choosing_folders: None,
            search_opened: None,
            confirm_folder_delete: None,
            settings_leave: None,
            confirm_remove: None,
            confirm_unsubscribe: None,
            assistant: assistant::State::default(),
            summary: None,
            confirm_block: None,
            source_view: None,
            palette: None,
            pending: None,
            outbox_sending: std::collections::HashMap::new(),
            outbox: Vec::new(),
            scheduled: Vec::new(),
            local: None,
            offline_changes: Vec::new(),
            in_flight: Vec::new(),
            moved: std::collections::HashMap::new(),
            emptying: std::collections::HashSet::new(),
            confirmed: std::collections::HashMap::new(),
            closing: false,
            work_offline: false,
            pane: None,
            reader_scroll: None,
            list_reveal: None,
            list_to_end: false,
            menu_targets: None,
            open_when_listed: None,
            reveal_folder: false,
            wanted: Arc::default(),
            unified: false,
            unified_role: Role::Inbox,
            origin: std::collections::HashMap::new(),
            sent: Vec::new(),
            conversations: threads::Conversations::default(),
            whole_conversation: false,
            calendar_view: calview::View::default(),
            calendar_day: chrono::Local::now().date_naive(),
            calendar_month: chrono::Local::now().date_naive().with_day(1).unwrap_or_default(),
            calendar_cache: Vec::new(),
            calendar_version: 0,
            calendar_open: None,
            calendar_anchor: None,
            calendar_morning: true,
            add_calendar: None,
            calendars_syncing: Default::default(),
            confirm_calendar_remove: None,
            calendar_logins: Default::default(),
            event_form: None,
            task_filter: tasks::Filter::default(),
            task_open: None,
            task_edit: tasks::Editing::default(),
            task_list: tasks::ListState::default(),
            task_ticked: Default::default(),
            task_folded: Default::default(),
            task_cache: None,
            reminders_next: 0,
            reminders_version: None,
            alarmed: None,
            task_due: None,
            task_deleting: None,
            confirm_task_delete: None,
            new_task_list: None,
            task_moves: Vec::new(),
            tasks_resync: Default::default(),
            task_from: None,
            return_to: None,
            task_message_ids: None,
            confirm_event_delete: None,
            unfolded: Vec::new(),
            folded_anchor: false,
            list_view: (0.0, 0.0),
            confirm_forget_marks: false,
            known: KnownCache::default(),
            filtering: Default::default(),
            filter_account: String::new(),
            filter_edit: None,
            running_filter: None,
            last_asked: None,
            visible_order: Default::default(),
            data_move: None,
            data_checking: false,
            trust_input: String::new(),
            spam_query: String::new(),
            compose_focus: None,
            refocus: 0,
            downloads_paused: false,
            confirm_open: None,
            attach_selected: std::collections::BTreeSet::new(),
            open_dir: store::data_dir().unwrap_or_else(|_| std::env::temp_dir()).join("open"),
            dictionaries: spelling::Dictionaries::new(spelling::dir(&store::data_dir().unwrap_or_else(|_| std::env::temp_dir()))),
            security: security::Form::default(),
            vault_job: None,
            unlock_skipped: false,
            unlocking: false,
            view_modes: std::collections::HashMap::new(),
            tabs: Vec::new(),
            section_tabs: Vec::new(),
            tab_seq: 0,
            restoring: Vec::new(),
            in_tab: false,
            screening: std::collections::HashMap::new(),
            show_suspicious: false,
            held_counts: Default::default(),
            checking: false,
            first_frame_logged: false,
            first_list_logged: false,
        };
        app.error = archive_error.or(vault_error);
        let _ = std::fs::remove_dir_all(&app.open_dir); // copies of attachments from an earlier run
        match store::load_settings() {
            Ok(settings) => app.settings = settings,
            Err(e) => app.error = Some(e),
        }
        if app.settings.diagnostics {
            diag::set(store::data_dir().ok().as_deref());
        }
        // Where the start went, up to the window: the vault and archive opened before the log could be.
        log::debug!("start: vault opened in {vault_opened:.0?}, archive in {:.0?}", began.elapsed() - vault_opened);
        let accounts_began = std::time::Instant::now();
        match store::load() {
            Ok(accounts) => accounts.into_iter().for_each(|a| {
                app.add_view(a);
            }),
            Err(e) => app.error = Some(e),
        }
        log::debug!("start: {} accounts set up in {:.0?}", app.accounts.len(), accounts_began.elapsed());
        app.here = Some(app.local_view());
        app.refresh_folders(LOCAL_SERIAL);
        app.read_drafts(); // what waited from the last session shows at once
        app.load_offline();
        app.ensure_local_book();
        app.restore_tabs();
        app.warm_known();
        log::debug!("start: app ready {:.0?} after start", diag::since_start());
        app
    }

    /// Loads in the background what the checks know of each account, so the first message opened
    /// does not wait for it.
    fn warm_known(&self) {
        let own: Vec<String> = self.accounts.iter().map(|v| v.account.address().to_owned()).collect();
        for view in &self.accounts {
            let (cache, archive, account, own, settings) = (self.known.clone(), self.archive.clone(), view.account.clone(), own.clone(), self.settings.clone());
            self.runtime.spawn_blocking(move || cache.get(&archive, &account, &own, &settings));
        }
    }

    /// Keeps the changes waiting for the server in the vault, encrypted like the mail, so they are
    /// made after a restart too. By account and message, which outlive a run; the folder is known again
    /// from the message.
    fn save_offline(&mut self) {
        let queued: Vec<(String, u64, Action)> = self.offline_changes.iter().filter_map(|(serial, _, id, action)| Some((self.view(*serial)?.account.key(), id.0, action.clone()))).collect();
        let path = std::path::Path::new(OFFLINE_CHANGES);
        let saved = if queued.is_empty() { self.vault.remove(path) } else { serde_json::to_vec(&queued).map_err(|e| MailError::Backend(e.to_string())).and_then(|json| self.vault.write(path, &json)) };
        if let Err(e) = saved {
            self.error = Some(format!("Changes waiting for the server may be lost when the app closes: {e}"));
        }
    }

    /// The changes a previous run left waiting for the server; they go once it answers. Read again when
    /// the stored mail is unlocked, as a locked vault cannot be read at start.
    fn load_offline(&mut self) {
        if !self.offline_changes.is_empty() {
            return;
        }
        let Some(json) = self.vault.read(std::path::Path::new(OFFLINE_CHANGES)).ok().flatten() else { return };
        let queued: Vec<(String, u64, Action)> = serde_json::from_slice(&json).unwrap_or_default();
        // A removed account's changes are dropped with it.
        self.offline_changes = queued.into_iter().filter_map(|(key, id, action)| Some((self.accounts.iter().find(|v| v.account.key() == key)?.serial, usize::MAX, MessageId(id), action))).collect();
    }

    /// Runs one mail call in the background and wakes the UI with its result.
    fn spawn(&self, fut: impl Future<Output = Event> + Send + 'static) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        self.runtime.spawn(async move {
            let _ = tx.send(fut.await); // the receiver is gone only when the app is closing
            ctx.request_repaint();
        });
    }

    /// Shows an account and starts loading its folders.
    fn add_view(&mut self, account: Account) -> u64 {
        self.insert_view(account, None)
    }

    /// Shows an account, at `position` or at the end, and returns its serial.
    fn insert_view(&mut self, account: Account, position: Option<usize>) -> u64 {
        let serial = self.next_serial;
        self.next_serial += 1;
        let (source, sender, error) = match store::password(&account) {
            Ok(password) => {
                // A missing password of its own makes the outgoing server refuse, which sending then says.
                let smtp_password = if account.smtp_user.is_some() { store::smtp_password(&account).unwrap_or_default() } else { password.clone() };
                let (sender, source) = (SmtpSender::new(&account, smtp_password), ImapSource::new(&account, password, self.archive.clone(), self.vault.clone()));
                (Some(Arc::new(source)), Some(Arc::new(sender)), None)
            }
            Err(e) => (None, None, Some(e)),
        };
        if let (Some(source), Some(sender)) = (&source, &sender) {
            source.set_offline(self.work_offline);
            sender.set_offline(self.work_offline);
        }
        if let Some(source) = source.clone() {
            // The archive answers at once; the server's list follows and replaces it.
            let cached = source.clone();
            self.spawn(async move { Event::Mailboxes(serial, cached.cached_mailboxes().await, false) });
            self.spawn(async move { Event::Mailboxes(serial, source.mailboxes().await, true) });
        }
        let progress = Arc::new(Progress::default());
        progress.paused.store(self.downloads_paused, std::sync::atomic::Ordering::Relaxed);
        let view = AccountView { serial, account, source, sender, mailboxes: Vec::new(), error, offline: None, progress, watch_stop: Arc::new(std::sync::atomic::AtomicBool::new(false)), watching: false, retrying: false, retry_wait: RETRY_FIRST, quota: None, server_totals: std::collections::HashMap::new() };
        match position {
            Some(at) => self.accounts.insert(at.min(self.accounts.len()), view),
            None => self.accounts.push(view),
        }
        serial
    }

    fn view(&self, serial: u64) -> Option<&AccountView> {
        self.accounts.iter().chain(self.here.as_ref()).find(|v| v.serial == serial)
    }

    fn view_mut(&mut self, serial: u64) -> Option<&mut AccountView> {
        self.accounts.iter_mut().chain(self.here.as_mut()).find(|v| v.serial == serial)
    }

    /// The folders on this computer, as an account without a server or a sender.
    fn local_view(&self) -> AccountView {
        let source = Arc::new(ImapSource::local(self.archive.clone(), self.vault.clone()));
        AccountView { serial: LOCAL_SERIAL, account: Account::local(), source: Some(source), sender: None, mailboxes: Vec::new(), error: None, offline: None, progress: Arc::default(), watch_stop: Arc::default(), watching: false, retrying: false, retry_wait: RETRY_FIRST, quota: None, server_totals: std::collections::HashMap::new() }
    }

    fn select_mailbox(&mut self, serial: u64, index: usize) {
        // Another folder picked: closing the message no longer goes back where it came from.
        self.return_to = None;
        let Some(view) = self.view(serial) else { return };
        if view.source.is_none() || view.mailboxes.get(index).is_none() {
            return;
        }
        let (key, name, delimiter) = (view.account.key(), &view.mailboxes[index].name, view.delimiter());
        // A folder opened from the palette or a link shows in the sidebar: its account and the folders it
        // is inside unfold, and the sidebar scrolls to it.
        let outer: Vec<String> = view.mailboxes.iter().filter(|m| views::is_inside(name, &m.name, delimiter)).map(|m| folder_open_key(&key, &m.name)).collect();
        self.send_pending(); // Undo puts mail back in the list it left
        let account_folded = self.settings.folded.remove(&key);
        let before = self.settings.folded.len();
        self.settings.folded.extend(outer);
        if account_folded || self.settings.folded.len() != before {
            self.save_settings();
        }
        self.reveal_folder = true;
        self.selected = Some((serial, index));
        self.unified = false;
        self.list_to_end = self.oldest_first();
        self.open_when_listed = None;
        self.searched.clear(); // a search runs again over this folder
        self.local = None;
        // The reading pane belonged to the list being left; tabs stay.
        self.tabs.retain(|t| t.pinned);
        self.in_tab = false;
        self.picked.clear();
        self.message = None;
        self.body = None;
        self.messages.clear();
        self.origin.clear();
        self.sent.clear();
        self.screening.clear();
        self.checking = false;
        self.load_folder(serial, index);
    }

    /// Shows the Inbox of every account together, newest first.
    fn show_all_inboxes(&mut self) {
        self.show_all(Role::Inbox);
    }

    /// Shows the folder of every account with `role` (the Inbox or Spam) together, newest first.
    fn show_all(&mut self, role: Role) {
        self.send_pending();
        self.selected = None;
        (self.unified, self.unified_role) = (true, role);
        self.list_to_end = self.oldest_first();
        self.open_when_listed = None;
        self.searched.clear(); // a search runs again over what is shown now
        self.local = None;
        self.tabs.retain(|t| t.pinned);
        self.in_tab = false;
        self.picked.clear();
        self.message = None;
        self.body = None;
        self.messages.clear();
        self.origin.clear();
        self.sent.clear();
        self.screening.clear();
        self.checking = false;
        for (serial, index) in self.shown() {
            self.load_folder(serial, index);
        }
    }

    /// Shows the drafts, the Outbox or the scheduled messages of every account, in the list's place.
    fn show_local(&mut self, local: Local) {
        self.send_pending();
        (self.selected, self.unified, self.local, self.show_suspicious) = (None, false, Some(local), false);
        self.tabs.retain(|t| t.pinned);
        self.in_tab = false;
        self.picked.clear();
        (self.message, self.body) = (None, None);
        self.messages.clear();
        self.origin.clear();
        self.sent.clear();
        self.screening.clear();
        self.read_drafts();
    }

    /// What was chosen on the row of a message kept on this computer: opened to change it (which
    /// unschedules it, as any opened Outbox message), sent now, kept as a plain draft, or deleted.
    fn kept_action(&mut self, serial: u64, draft: drafts::DraftData, action: views::DraftAction) {
        let Some(key) = self.view(serial).map(|v| v.account.key()) else { return };
        let result = match action {
            views::DraftAction::Open => {
                if self.compose.is_none() {
                    self.start_compose(Some(compose::Compose::from_draft(serial, draft)));
                }
                Ok(())
            }
            views::DraftAction::SendNow => drafts::save(&self.vault, &key, &drafts::DraftData { send_at: None, ..draft }),
            views::DraftAction::Unschedule => {
                self.notice = Some(("Moved back to Drafts".into(), std::time::Instant::now()));
                drafts::save(&self.vault, &key, &drafts::DraftData { queued: false, send_at: None, ..draft })
            }
            views::DraftAction::Delete => self.forget_draft(serial, &key, &draft.id, true),
            views::DraftAction::None => return,
        };
        if let Err(e) = result {
            self.error = Some(format!("Could not change the draft: {e}"));
        }
        self.read_drafts();
        if matches!(action, views::DraftAction::SendNow) {
            self.send_outbox(serial);
        }
    }

    fn filter_page_action(&mut self, action: filters::PageAction) {
        use filters::PageAction;
        let filters = &mut self.settings.filters;
        match action {
            PageAction::Account(key) => self.filter_account = key,
            PageAction::New => self.filter_edit = Some((None, Filter { account: self.filter_account.clone(), enabled: true, all: true, ..Filter::default() })),
            PageAction::Edit(at) => self.filter_edit = filters.get(at).map(|f| (Some(at), f.clone())),
            PageAction::Toggle(at) => {
                if let Some(f) = filters.get_mut(at) {
                    f.enabled = !f.enabled;
                }
                self.save_settings();
            }
            PageAction::Delete(at) => {
                if at < filters.len() {
                    filters.remove(at);
                }
                self.save_settings();
            }
            PageAction::Up(at, up) => {
                // Past the filters of other accounts in between, to the next one of the same account.
                let account = filters.get(at).map(|f| f.account.clone()).unwrap_or_default();
                let other = if up { (0..at).rev().find(|&i| filters[i].account == account) } else { (at + 1..filters.len()).find(|&i| filters[i].account == account) };
                if let Some(other) = other {
                    filters.swap(at, other);
                    self.save_settings();
                }
            }
            PageAction::RunNow(at) => {
                if let Some(serial) = self.accounts.iter().find(|v| self.settings.filters.get(at).is_some_and(|f| f.account == v.account.key())).map(|v| v.serial) {
                    // Shown as running only once it has started (it does not while another run goes on).
                    let idle = !self.filtering.contains(&serial);
                    self.run_filters(serial, Some(at));
                    if idle && self.filtering.contains(&serial) {
                        self.running_filter = Some(at);
                    }
                }
            }
        }
    }

    /// The dialog that makes or changes a filter.
    fn filter_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some((at, filter)) = &mut self.filter_edit else { return };
        let view = self.accounts.iter().find(|v| v.account.key() == filter.account);
        let folders: Vec<(String, String)> = view.map(|v| v.mailboxes.iter().filter(|m| m.role != Role::Inbox).map(|m| (m.name.clone(), views::folder_path(&m.name, m.role, m.delimiter))).collect()).unwrap_or_default();
        let serial = view.map(|v| v.serial);
        match filters::editor(ctx, t, filter, &folders) {
            Some(true) => {
                let filter = filter.clone();
                match *at {
                    Some(at) if at < self.settings.filters.len() => self.settings.filters[at] = filter,
                    _ => self.settings.filters.push(filter),
                }
                self.filter_edit = None;
                self.save_settings();
                // The first filter of an account marks where new mail starts for it.
                if let Some(serial) = serial {
                    self.run_filters(serial, None);
                }
            }
            Some(false) => self.filter_edit = None,
            None => {}
        }
    }

    /// Runs account `serial`'s filters in the background: on the Inbox mail they have not seen, or with
    /// `only` (Run now) that one filter on all of the Inbox. The first time an account has filters, the
    /// mail already there counts as seen: filters are for what arrives.
    fn run_filters(&mut self, serial: u64, only: Option<usize>) {
        let Some(view) = self.view(serial) else { return };
        let key = view.account.key();
        let filters: Vec<Filter> = match only {
            Some(at) => self.settings.filters.get(at).filter(|f| f.account == key).map(|f| Filter { enabled: true, ..f.clone() }).into_iter().collect(),
            None => self.settings.filters.iter().filter(|f| f.account == key && f.enabled).cloned().collect(),
        };
        let (Some(source), Some(inbox)) = (view.source.clone(), view.mailboxes.iter().find(|m| m.role == Role::Inbox).map(|m| m.name.clone())) else { return };
        if filters.is_empty() || self.filtering.contains(&serial) {
            return;
        }
        let highest = self.archive.uid_range(&key, &inbox).ok().flatten().map_or(0, |(_, hi, _)| hi);
        let above = match (only, self.settings.filtered_upto.get(&key)) {
            (Some(_), _) => 0,
            // A folder emptied and numbered anew on the server (UIDVALIDITY) starts over from its newest.
            (None, Some(&upto)) if upto <= highest => upto,
            (None, _) => {
                self.settings.filtered_upto.insert(key, highest);
                self.save_settings();
                return;
            }
        };
        // Mail held as suspicious waits for the user's word, not for a rule.
        let held: std::collections::HashSet<MessageId> = self.screening.iter().filter(|(_, s)| s.place == screen::Place::Spam).map(|(id, _)| *id).collect();
        let archive = self.archive.clone();
        self.filtering.insert(serial);
        self.spawn(async move {
            let arrived = match archive.arrived(&key, &inbox, above) {
                Ok(arrived) => arrived,
                Err(e) => return Event::Filtered(serial, None, 0, 0, Some(e.to_string())),
            };
            let (mut upto, mut matched, mut moved, mut error) = (above, 0, 0, None);
            for (uid, message, recipients) in arrived {
                if !held.contains(&message.id) {
                    let actions = filters::actions(&filters, &message, &recipients);
                    matched += usize::from(!actions.is_empty());
                    for action in actions {
                        let removes = action.removes();
                        match perform(source.clone(), message.id, action).await {
                            Ok(()) => moved += usize::from(removes),
                            // Tried again with the next sync, from this message on.
                            Err(MailError::Offline(_)) => return Event::Filtered(serial, only.is_none().then_some(upto), matched, moved, None),
                            Err(e) => error = Some(e.to_string()),
                        }
                    }
                }
                upto = uid;
            }
            Event::Filtered(serial, only.is_none().then_some(upto), matched, moved, error)
        });
    }

    /// Reads the messages of `folder` (folder `index` of account `serial`) from the archive, in the
    /// background. In an Inbox where suspicious mail is held, the verdicts kept from before come with
    /// them the first time, so held mail never shows and the window does not wait to read them.
    fn list(&self, serial: u64, index: usize, source: Arc<ImapSource>, folder: String) {
        let inbox = self.view(serial).and_then(|v| v.mailboxes.get(index)).is_some_and(|m| m.role == Role::Inbox);
        let loaded = self.screening.keys().any(|id| self.origin.get(id) == Some(&serial));
        let verdicts = (inbox && self.settings.hold_suspicious && !loaded).then(|| (self.archive.clone(), self.view(serial).map(|v| v.account.key()).unwrap_or_default()));
        self.spawn(async move {
            let began = std::time::Instant::now();
            let messages = source.messages(&folder).await;
            let read = began.elapsed();
            let kept = verdicts.and_then(|(archive, key)| archive.verdicts(&key, &folder).ok()).unwrap_or_default();
            let kept: Vec<_> = kept.into_iter().filter_map(|(id, json)| Some((id, serde_json::from_str(&json).ok()?))).collect();
            log::debug!("folder {index}: {} messages read in {read:.0?}, {} verdicts in {:.0?}", messages.as_ref().map_or(0, Vec::len), kept.len(), began.elapsed() - read);
            Event::Messages(serial, index, messages, kept)
        });
    }

    /// Reads folder `index` of account `serial` from the archive, its Sent folder for conversations,
    /// and brings it up to date from the server.
    fn load_folder(&mut self, serial: u64, index: usize) {
        let Some(view) = self.view(serial) else { return };
        let (Some(source), Some(mailbox)) = (view.source.clone(), view.mailboxes.get(index)) else { return };
        let name = mailbox.name.clone();
        let sent_folder = view.mailboxes.iter().find(|m| m.role == Role::Sent && m.name != name).map(|m| m.name.clone());
        self.list(serial, index, source.clone(), name.clone());
        if let Some(sent) = sent_folder {
            let local = source.clone();
            self.spawn(async move { Event::SentList(serial, index, local.messages(&sent).await) });
        }
        self.start_sync(serial, index, source, name);
    }

    /// The folders whose messages the list shows, as (account, folder index): the one selected, or
    /// every account's Inbox.
    fn shown(&self) -> Vec<(u64, usize)> {
        if !self.unified {
            return self.selected.into_iter().collect();
        }
        self.accounts.iter().filter_map(|v| Some((v.serial, v.mailboxes.iter().position(|m| m.role == self.unified_role)?))).collect()
    }

    fn shows(&self, serial: u64, index: usize) -> bool {
        self.shown().contains(&(serial, index))
    }

    /// Starts watching an account's Inbox (IDLE, or polling) so new mail shows up by itself.
    fn start_watch(&mut self, serial: u64) {
        let Some(view) = self.view_mut(serial) else { return };
        let (Some(source), Some(inbox)) = (view.source.clone(), view.mailboxes.iter().find(|m| m.role == Role::Inbox).map(|m| m.name.clone())) else { return };
        if std::mem::replace(&mut view.watching, true) {
            return;
        }
        let (stop, tx, ctx) = (view.watch_stop.clone(), self.tx.clone(), self.ctx.clone());
        self.runtime.spawn(async move {
            use std::sync::atomic::Ordering::Relaxed;
            let mut wait = std::time::Duration::from_secs(15);
            let notify = || {
                let _ = tx.send(Event::Changed(serial));
                ctx.request_repaint();
            };
            while !stop.load(Relaxed) {
                if source.watch(&inbox, &notify, &stop).await.is_ok() {
                    break; // asked to stop
                }
                // The connection was lost (or never worked): try again, less and less often.
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(std::time::Duration::from_secs(300));
            }
        });
    }

    /// Starts the background download for an account unless one is running.
    fn start_download(&mut self, serial: u64) {
        let Some(view) = self.view(serial) else { return };
        let (Some(source), keep, progress) = (view.source.clone(), view.account.keep, view.progress.clone()) else { return };
        if keep == Keep::Opened || progress.running.swap(true, std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        progress.total.store(0, std::sync::atomic::Ordering::Relaxed);
        progress.done.store(0, std::sync::atomic::Ordering::Relaxed);
        let ctx = self.ctx.clone();
        self.spawn(async move {
            // Wake the window now and then so the status bar moves while batches arrive.
            let ticker = tokio::spawn({
                let ctx = ctx.clone();
                async move {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                        ctx.request_repaint();
                    }
                }
            });
            let result = source.download(keep, &progress).await;
            ticker.abort();
            progress.running.store(false, std::sync::atomic::Ordering::Relaxed);
            progress.set_activity("");
            Event::Downloaded(serial, result)
        });
    }

    /// Brings a folder of the archive up to date in the background.
    fn start_sync(&mut self, serial: u64, index: usize, source: Arc<ImapSource>, folder: String) {
        self.syncing += 1;
        self.spawn(async move { Event::Synced(serial, index, source.sync(&folder).await) });
    }

    /// Shows message `id` of the folder shown in the reading pane.
    fn select_message(&mut self, id: MessageId) {
        self.open_message(id, false);
    }

    /// Shows message `id`: in the reading pane, or `pin`, in its tab (opened if need be).
    fn open_message(&mut self, id: MessageId, pin: bool) {
        let listed = self.messages.iter().find(|m| m.id == id).and_then(|m| Some(tabs::Tab { serial: self.serial_of(id)?, message: m.clone(), role: self.role(), pinned: pin, source: false, opened: 0 }));
        let tabbed = || self.tabs.iter().find(|t| t.message.id == id).map(|t| tabs::Tab { serial: t.serial, message: t.message.clone(), role: t.role, pinned: pin, source: false, opened: 0 });
        if let Some(tab) = listed.or_else(tabbed) {
            self.open(tab);
        }
    }

    /// Shows `tab`'s message, from any folder: in the reading pane, or when pinned, in its tab.
    fn open(&mut self, mut tab: tabs::Tab) {
        self.picked.clear();
        // Without the reading pane there is nowhere else to read it.
        tab.pinned |= !self.settings.reading_pane;
        let (id, unread) = (tab.message.id, tab.message.unread);
        // Suspicious mail and spam are opened to judge them, not to read them.
        let judging = self.show_suspicious || tab.role == Role::Junk;
        let at = match tabs::slot(&self.tabs, id, tab.pinned) {
            tabs::Slot::Existing(at) => at,
            tabs::Slot::Replace(preview) => {
                self.tabs[preview] = tab;
                preview
            }
            tabs::Slot::Push => {
                self.tab_seq += 1;
                tab.opened = self.tab_seq;
                self.tabs.push(tab);
                self.tabs.len() - 1
            }
        };
        // Also when it is the active one but its text is not there (only selected, or failed before).
        if self.active() != Some(at) || self.body.is_none() {
            self.activate(at);
        }
        // Its unread messages and the latest open around it, read in a row.
        if self.threaded() {
            let members: Vec<MessageId> = self.conversations.members(id).iter().copied().filter(|m| self.summary_of(*m).is_some()).collect();
            let last = members.last().copied();
            for m in members {
                if m != id && (Some(m) == last || self.summary_of(m).is_some_and(|s| s.unread)) {
                    self.unfold(m);
                }
            }
        }
        // Reading a conversation reads all of it, as its row shows it unread while any message is.
        let unread_here: Vec<MessageId> = self.conversation(id).into_iter().filter(|m| *m != id && self.summary_of(*m).is_some_and(|s| s.unread)).collect();
        if !judging && unread {
            self.act(id, Action::Unread(false));
        }
        if !judging {
            unread_here.into_iter().for_each(|m| self.act(m, Action::Unread(false)));
        }
    }

    /// Reads `message` of account `serial` and runs the checks on it, as a task to spawn; `None` when the
    /// account is not connected.
    fn read_message(&self, serial: u64, message: MessageSummary) -> Option<impl std::future::Future<Output = Result<Box<Prepared>, MailError>> + Send + 'static> {
        let view = self.view(serial)?;
        let (source, account) = (view.source.clone()?, view.account.clone());
        let own: Vec<String> = self.accounts.iter().map(|v| v.account.address().to_owned()).collect();
        let (archive, settings, cache) = (self.archive.clone(), self.settings.clone(), self.known.clone());
        // The user's own mail is not checked; mail checked whole when it arrived keeps those findings,
        // unless its sender has been marked since.
        let own_mail = matches!(self.role_of(message.id), Role::Sent | Role::Drafts);
        let kept = self.screening.get(&message.id).filter(|s| s.whole && self.settings.mark_of(&s.key).is_none()).map(|s| s.findings.clone());
        Some(async move {
            let started = std::time::Instant::now();
            let body = source.body(message.id).await?;
            let read = started.elapsed();
            // The checks load what the account knows and train the spam model: seconds on a big mailbox, never on the UI thread.
            let prepared = tokio::task::spawn_blocking(move || {
                let checks = std::time::Instant::now();
                let findings = match kept {
                    _ if own_mail => Vec::new(),
                    Some(findings) => findings,
                    None => cache.get(&archive, &account, &own, &settings).map(|known| screen::findings(&known, &message.from, &message.address, &body, &source.auth_server())).unwrap_or_default(),
                };
                let checks = checks.elapsed();
                let prepared = Box::new(Prepared::new(body, findings));
                log::debug!("message {}: read in {read:.0?}, checked in {checks:.0?}, ready in {:.0?}", message.id.0, started.elapsed());
                prepared
            });
            prepared.await.map_err(|e| MailError::Backend(e.to_string()))
        })
    }

    /// Opens message `id` of the open conversation in the reader, reading its text in the background.
    fn unfold(&mut self, id: MessageId) {
        if self.message == Some(id) {
            self.folded_anchor = false;
            return;
        }
        if self.unfolded.iter().any(|u| u.id == id) {
            return;
        }
        let Some(read) = self.serial_of(id).zip(self.summary_of(id).cloned()).and_then(|(serial, m)| self.read_message(serial, m)) else { return };
        self.unfolded.push(Unfolded { id, body: None });
        self.spawn(async move { Event::Unfolded(id, read.await) });
    }

    /// The message an answer goes to: the latest of the conversation of `id`, as in every threaded client.
    fn latest_of(&self, id: MessageId) -> MessageId {
        if !self.threaded() {
            return id;
        }
        self.conversations.members(id).iter().rev().copied().find(|m| self.summary_of(*m).is_some()).unwrap_or(id)
    }

    /// Shows tab `at` in the reader. Its message is loaded again: from this computer when stored, so
    /// switching is quick without keeping every open message in memory.
    fn activate(&mut self, at: usize) {
        let Some(tab) = self.tabs.get(at) else { return };
        let (serial, id, pinned) = (tab.serial, tab.message.id, tab.pinned);
        self.body_failed = None;
        if tab.source {
            let subject = tab.message.subject.clone();
            (self.in_tab, self.message, self.body) = (true, Some(id), None);
            self.source_view = Some(SourceView { id, subject, lines: None, size: 0, find: None, select: Selection::default() });
            match self.view(serial).and_then(|v| v.source.clone()) {
                Some(source) => self.spawn(async move { Event::Source(id, source.source(id).await) }),
                None => self.source_view = Some(SourceView { id, subject: String::new(), lines: Some(Err("its account is not connected".into())), size: 0, find: None, select: Selection::default() }),
            }
            return;
        }
        self.source_view = None;
        let Some(read) = self.read_message(serial, tab.message.clone()) else {
            // Never a reader waiting for nothing: an account without a connection says so.
            (self.in_tab, self.message, self.body) = (pinned, Some(id), None);
            self.body_failed = Some((id, "Its account is not connected. Check its password in Settings.".into()));
            return;
        };
        let wanted = self.wanted.clone();
        self.in_tab = pinned;
        self.whole_conversation &= self.message.is_some_and(|m| self.conversations.same(m, id));
        let conversations = &self.conversations;
        self.unfolded.retain(|u| u.id != id && conversations.same(u.id, id));
        self.message = Some(id);
        self.body = None;
        self.view_modes.retain(|m, _| conversations.same(*m, id));
        self.folded_anchor = false;
        self.attach_selected.clear();
        wanted.store(id.0, std::sync::atomic::Ordering::Relaxed);
        let asked = std::time::Instant::now();
        // Paging through the list asks for many messages in a row: only the one it stops on is read. A
        // message asked for on its own (a click, the first key) is read at once.
        let paging = self.last_asked.replace(asked).is_some_and(|last| asked - last < std::time::Duration::from_millis(150));
        self.spawn(async move {
            if paging {
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            }
            if wanted.load(std::sync::atomic::Ordering::Relaxed) != id.0 {
                return Event::Body(serial, id, Err(MailError::NotFound)); // dropped: another message is shown now
            }
            let body = read.await;
            log::debug!("message {}: shown {:.0?} after it was asked for", id.0, asked.elapsed());
            Event::Body(serial, id, body)
        });
    }

    /// Back to the mail, with the message that was in the reading pane.
    fn show_mail(&mut self) {
        match self.tabs.iter().position(|t| !t.pinned) {
            Some(pane) => self.activate(pane),
            None => {
                self.in_tab = false;
                self.body = None;
                // Without the reading pane the message stays selected, so the keys go on from it; with
                // the pane, nothing is shown beside the list.
                if self.settings.reading_pane {
                    self.message = None;
                }
            }
        }
    }

    /// Closes message tab `at`; when it was shown, where it was opened from takes its place, as a
    /// browser goes back to the tab that opened one.
    fn close_tab(&mut self, at: usize) {
        if !self.tabs.get(at).is_some_and(|t| t.pinned) {
            return;
        }
        let was_open = self.current_tab() == BarTab::Message(at);
        let from = self.return_to.filter(|(id, _)| self.tabs[at].message.id == *id).map(|(_, from)| from);
        self.tabs.remove(at);
        if was_open {
            self.return_to = None;
            let open: Vec<Section> = self.section_tabs.iter().map(|(s, _)| *s).collect();
            self.go_to(back_from_message(from, &open));
        }
    }

    /// Closes the tab of a part of the app; when it was shown, the tab before it takes its place.
    fn close_section(&mut self, section: Section) {
        let before = self.tab_before(BarTab::Section(section));
        self.section_tabs.retain(|(s, _)| *s != section);
        if self.section == section {
            self.go_to(before);
        }
    }

    /// The tabs of the bar in order: the mail, then the others as they were opened.
    fn bar(&self) -> Vec<BarTab> {
        let mut opened: Vec<(u64, BarTab)> = self.section_tabs.iter().map(|(s, at)| (*at, BarTab::Section(*s))).collect();
        opened.extend(self.tabs.iter().enumerate().filter(|(_, t)| t.pinned).map(|(i, t)| (t.opened, BarTab::Message(i))));
        opened.sort_by_key(|(at, _)| *at);
        std::iter::once(BarTab::Mail).chain(opened.into_iter().map(|(_, tab)| tab)).collect()
    }

    /// The tab shown.
    fn current_tab(&self) -> BarTab {
        match self.active() {
            _ if self.section != Section::Mail => BarTab::Section(self.section),
            Some(at) if self.in_tab => BarTab::Message(at),
            _ => BarTab::Mail,
        }
    }

    /// The tab before `tab` in the bar, the mail for the first.
    fn tab_before(&self, tab: BarTab) -> BarTab {
        let bar = self.bar();
        bar.iter().position(|t| *t == tab).and_then(|at| at.checked_sub(1)).map_or(BarTab::Mail, |at| bar[at])
    }

    /// Shows `tab`, as it was left.
    fn go_to(&mut self, tab: BarTab) {
        match tab {
            BarTab::Mail => {
                self.section = Section::Mail;
                if self.in_tab {
                    self.show_mail();
                }
            }
            BarTab::Section(section) => self.section = section,
            BarTab::Message(at) => {
                self.section = Section::Mail;
                if self.current_tab() != tab {
                    self.activate(at);
                }
            }
        }
    }

    /// Opens again the tabs of the last run: the parts of the app at once, the messages once their
    /// account's folders are read.
    fn restore_tabs(&mut self) {
        let shown = self.settings.shown_tab;
        for (i, tab) in self.settings.open_tabs.clone().into_iter().enumerate() {
            let opened = i as u64 + 1;
            match tab {
                beavermail_core::OpenTab::Section(key) => {
                    let Some(section) = Section::from_key(&key) else { continue };
                    self.section_tabs.push((section, opened));
                    if shown == Some(i) {
                        self.section = section;
                    }
                }
                beavermail_core::OpenTab::Message { id, source } => self.restoring.push(Restoring { opened, id: MessageId(id), source, shown: shown == Some(i), found: None }),
            }
        }
        self.tab_seq = self.settings.open_tabs.len() as u64;
    }

    /// Opens the message tabs of the last run whose account's folders are read; one no longer on this
    /// computer, or whose account or folder is gone, is left out.
    fn reopen_tabs(&mut self) {
        if self.restoring.is_empty() || self.vault.is_locked() {
            return;
        }
        for mut tab in std::mem::take(&mut self.restoring) {
            if tab.found.is_none() {
                match self.archive.hit(tab.id) {
                    Ok(Some(found)) => tab.found = Some(found),
                    Ok(None) => continue,
                    Err(e) => {
                        log::warn!("tab of message {} not opened again: {e}", tab.id.0);
                        continue;
                    }
                }
            }
            let Some((key, hit)) = &tab.found else { continue };
            let Some(view) = self.accounts.iter().chain(self.here.as_ref()).find(|v| v.account.key() == *key) else { continue };
            if view.mailboxes.is_empty() {
                self.restoring.push(tab); // its folders are not read yet
                continue;
            }
            let Some(role) = view.mailboxes.iter().find(|m| m.name == hit.folder).map(|m| m.role) else { continue };
            self.tabs.push(tabs::Tab { serial: view.serial, message: hit.message.clone(), role, pinned: true, source: tab.source, opened: tab.opened });
            if tab.shown && self.current_tab() == BarTab::Mail {
                self.activate(self.tabs.len() - 1);
            }
        }
    }

    /// The tabs to open again at the next start, and which of them is shown.
    fn tabs_to_keep(&self) -> (Vec<beavermail_core::OpenTab>, Option<usize>) {
        let current = self.current_tab();
        let mut kept: Vec<(u64, beavermail_core::OpenTab, bool)> = self.section_tabs.iter().map(|(s, at)| (*at, beavermail_core::OpenTab::Section(s.key().to_owned()), current == BarTab::Section(*s))).collect();
        kept.extend(self.tabs.iter().enumerate().filter(|(_, t)| t.pinned).map(|(i, t)| (t.opened, beavermail_core::OpenTab::Message { id: t.message.id.0, source: t.source }, current == BarTab::Message(i))));
        kept.extend(self.restoring.iter().map(|t| (t.opened, beavermail_core::OpenTab::Message { id: t.id.0, source: t.source }, t.shown && current == BarTab::Mail)));
        kept.sort_by_key(|(at, ..)| *at);
        let shown = kept.iter().position(|(_, _, shown)| *shown);
        (kept.into_iter().map(|(_, tab, _)| tab).collect(), shown)
    }

    /// Moves the tab at place `from` of the bar to place `to` (never before the mail's).
    fn move_tab(&mut self, from: usize, to: usize) {
        let mut bar = self.bar();
        if from == 0 || to == 0 || from >= bar.len() || to >= bar.len() {
            return;
        }
        let tab = bar.remove(from);
        bar.insert(to, tab);
        for (place, tab) in bar.into_iter().enumerate() {
            let opened = place as u64;
            match tab {
                BarTab::Mail => {}
                BarTab::Section(section) => self.section_tabs.iter_mut().filter(|(s, _)| *s == section).for_each(|(_, at)| *at = opened),
                BarTab::Message(at) => self.tabs[at].opened = opened,
            }
        }
    }

    /// Ctrl+Tab: each tab of the bar, round.
    fn cycle_tabs(&mut self, back: bool) {
        let bar = self.bar();
        let now = bar.iter().position(|t| *t == self.current_tab()).unwrap_or(0);
        let count = bar.len();
        self.go_to(bar[if back { (now + count - 1) % count } else { (now + 1) % count }]);
    }

    /// The index of the tab shown: a message tab, or the reading pane's.
    fn active(&self) -> Option<usize> {
        let id = self.message?;
        let source = self.showing_source();
        self.tabs.iter().position(|t| t.message.id == id && t.pinned == self.in_tab && t.source == source)
    }

    /// The tab shown.
    fn open_tab(&self) -> Option<&tabs::Tab> {
        self.active().map(|at| &self.tabs[at])
    }

    /// A message of the folder shown, of a tab or of the search results.
    fn summary_of(&self, id: MessageId) -> Option<&MessageSummary> {
        self.messages
            .iter()
            .find(|m| m.id == id)
            .or_else(|| self.tabs.iter().find(|t| t.message.id == id).map(|t| &t.message))
            .or_else(|| self.hits.iter().find(|(_, h)| h.message.id == id).map(|(_, h)| &h.message))
            .or_else(|| self.sent.iter().find(|m| m.id == id))
    }

    /// The list shows conversations: on in Settings, and not in search results, the suspicious mail,
    /// Drafts or Spam, where each message is judged or edited alone.
    fn threaded(&self) -> bool {
        self.settings.threads && !self.searching() && !self.show_suspicious && !matches!(self.role(), Role::Drafts | Role::Junk)
    }

    /// The messages of the folder shown that a command on `id` applies to: its whole conversation
    /// there when the list shows conversations, else `id` alone.
    fn conversation(&self, id: MessageId) -> Vec<MessageId> {
        if !self.threaded() || !self.messages.iter().any(|m| m.id == id) {
            return vec![id];
        }
        let ids: Vec<MessageId> = self.conversations.members(id).iter().copied().filter(|m| self.messages.iter().any(|x| x.id == *m)).collect();
        if ids.is_empty() { vec![id] } else { ids }
    }

    /// The account of message `id`: its tab's or search result's, which may not be the folder shown's.
    fn serial_of(&self, id: MessageId) -> Option<u64> {
        let tab = self.tabs.iter().find(|t| t.message.id == id).map(|t| t.serial);
        let hit = || self.hits.iter().find(|(_, h)| h.message.id == id).map(|(s, _)| *s);
        // A message of none of those (a file of the Attachments section): its account, as the archive knows it.
        let archived = || self.archive.locate(id).ok().flatten().and_then(|at| self.accounts.iter().chain(self.here.as_ref()).find(|v| v.account.key() == at.account).map(|v| v.serial));
        tab.or_else(hit).or_else(|| self.origin.get(&id).copied()).or_else(archived).or(self.selected.map(|(s, _)| s))
    }

    /// What the folder of message `id` is for: its tab's, its search result's, or the folder shown.
    fn role_of(&self, id: MessageId) -> Role {
        let tab = self.tabs.iter().find(|t| t.message.id == id).map(|t| t.role);
        let hit = || self.hits.iter().find(|(_, h)| h.message.id == id).and_then(|(s, h)| self.view(*s)?.mailboxes.iter().find(|m| m.name == h.folder)).map(|m| m.role);
        tab.or_else(hit).unwrap_or_else(|| self.role())
    }

    /// The messages listed, in order: the search results while searching, else the folder's.
    fn listed(&self) -> Vec<MessageId> {
        if self.searching() { self.hits.iter().map(|(_, h)| h.message.id).collect() } else { self.visible().iter().map(|m| m.id).collect() }
    }

    /// Moves the selection to listed message `id`: shown in the reading pane, or without the pane only
    /// selected (Enter or a double click opens it in a tab).
    fn move_to(&mut self, id: MessageId) {
        self.picked.clear();
        if self.settings.reading_pane {
            self.show_listed(id);
        } else {
            // Only selected: nothing of it is loaded, and the text of the one before is not its text.
            self.message = Some(id);
            self.body = None;
            self.body_failed = None;
        }
    }

    /// Shows a listed message in the reading pane: a search result where it is, or one of the folder.
    fn show_listed(&mut self, id: MessageId) {
        match self.hits.iter().find(|(_, h)| h.message.id == id).cloned().filter(|_| self.searching()) {
            Some((serial, hit)) => self.open_hit(serial, &hit, false),
            None => self.select_message(id),
        }
    }

    /// The folder role the picked messages share, or `Other` when they come from different kinds of folder.
    fn picked_role(&self) -> Role {
        self.role_of_all(&self.picked)
    }

    /// The folder role messages `ids` share, or `Other` when they come from different kinds of folder.
    fn role_of_all(&self, ids: &[MessageId]) -> Role {
        let mut roles = ids.iter().map(|id| self.role_of(*id));
        let first = roles.next().unwrap_or(Role::Other);
        if roles.all(|r| r == first) { first } else { Role::Other }
    }

    /// Applies a write to the list at once and sends it to the server; a failure reloads the folder.
    fn act(&mut self, id: MessageId, action: Action) {
        if matches!(action, Action::Reply | Action::ReplyAll | Action::Forward) {
            return;
        }
        // The message's account: its tab's, which may not be the folder shown, or the folder's.
        let Some(serial) = self.serial_of(id) else { return };
        let index = self.shown().into_iter().find(|(s, _)| *s == serial).map_or(usize::MAX, |(_, i)| i);
        let Some(source) = self.view(serial).and_then(|v| v.source.clone()) else { return };
        // One shown in the folder it is moving to, before the server has it there.
        if let Some(moving) = self.moved.get(&id) {
            if moving.confirmed || self.in_flight.iter().any(|c| c.2 == id) {
                // Opening it reads it: the server's copy where it went comes with its own state.
                if !matches!(action, Action::Unread(_)) {
                    self.notice = Some((format!("“{}” is still on its way: try again in a moment", moving.summary.subject), std::time::Instant::now()));
                }
                return;
            }
            if action.removes() {
                self.redirect(serial, id, action);
                return;
            }
        }
        let pos = self.messages.iter().position(|m| m.id == id);
        let summary = self.summary_of(id).cloned();
        let (known, was_unread) = (summary.is_some(), summary.as_ref().is_some_and(|m| m.unread));
        // The folder it is in, shown or not (a search result, a tab): for one moving, where it goes.
        let folder = match self.moved.get(&id) {
            Some(moving) => moving.to.clone(),
            None => self.archive.locate(id).ok().flatten().map(|at| at.folder),
        };
        let home = folder.and_then(|f| self.view(serial)?.mailboxes.iter().position(|m| m.name == f)).unwrap_or(index);
        if let (Some(moving), Action::Unread(unread)) = (self.moved.get_mut(&id), &action) {
            moving.summary.unread = *unread;
        }
        // Archive, Move to Trash and to another folder of a listed message wait, so Undo can put it back.
        let undoable = matches!(action, Action::Archive | Action::Trash | Action::Move(_)) && self.role_of(id) != Role::Trash;
        let kept = pos.filter(|_| undoable).map(|p| (p, self.messages[p].clone()));
        if let Some(pos) = pos {
            match action {
                Action::Unread(unread) => self.messages[pos].unread = unread,
                Action::Pin(on) => self.messages[pos].pinned = on,
                Action::Star(on) => self.messages[pos].starred = on,
                Action::Label(..) | Action::Keyword(..) => {
                    if let Some((keyword, on)) = action.label() {
                        set_label(&mut self.messages[pos].labels, &keyword, on);
                    }
                }
                _ => drop(self.messages.remove(pos)),
            }
        }
        let unread_change = match action {
            Action::Unread(unread) => i32::from(unread) - i32::from(was_unread),
            _ if action.removes() => -i32::from(was_unread),
            _ => 0,
        };
        if let Some(mailbox) = self.view_mut(serial).and_then(|v| v.mailboxes.get_mut(home)) {
            mailbox.unread = mailbox.unread.saturating_add_signed(unread_change);
            if known && action.removes() {
                mailbox.total = mailbox.total.saturating_sub(1);
            }
        }
        // And into the folder it goes to, at once too, listed there until the archive has it.
        if action.removes()
            && let Some(summary) = summary
        {
            let to = self.destination(serial, id, &action);
            self.shift(serial, to.as_deref(), 1, was_unread);
            self.moved.insert(id, Moved { serial, summary, to, confirmed: false });
        }
        if let Action::Unread(unread) = action {
            self.tabs.iter_mut().filter(|t| t.message.id == id).for_each(|t| t.message.unread = unread);
            self.hits.iter_mut().filter(|(_, h)| h.message.id == id).for_each(|(_, h)| h.message.unread = unread);
        }
        if let Some((keyword, on)) = action.label() {
            self.tabs.iter_mut().filter(|t| t.message.id == id).for_each(|t| set_label(&mut t.message.labels, &keyword, on));
            self.hits.iter_mut().filter(|(_, h)| h.message.id == id).for_each(|(_, h)| set_label(&mut h.message.labels, &keyword, on));
        }
        if let Action::Star(on) = action {
            self.tabs.iter_mut().filter(|t| t.message.id == id).for_each(|t| t.message.starred = on);
            self.hits.iter_mut().filter(|(_, h)| h.message.id == id).for_each(|(_, h)| h.message.starred = on);
        }
        if let Action::Pin(on) = action {
            self.tabs.iter_mut().filter(|t| t.message.id == id).for_each(|t| t.message.pinned = on);
            self.hits.iter_mut().filter(|(_, h)| h.message.id == id).for_each(|(_, h)| h.message.pinned = on);
            // Pinned, it moves to the top (unpinned, back among the rest): the list follows the open one there.
            if let Some(open) = self.message.filter(|m| self.conversations.same(*m, id)) {
                self.list_reveal = self.listed().iter().position(|m| self.conversations.same(*m, open));
            }
        }
        match kept {
            Some((pos, message)) => {
                let delimiter = self.view(serial).and_then(AccountView::delimiter);
                let pending = self.pending.get_or_insert_with(|| Pending { text: String::new(), until: std::time::Instant::now(), items: Vec::new() });
                pending.items.push((serial, index, action.clone(), message, pos));
                pending.until = std::time::Instant::now() + std::time::Duration::from_secs(UNDO_SECS);
                let n = pending.items.len();
                let s = if n == 1 { "" } else { "s" };
                pending.text = match &action {
                    Action::Archive => format!("Archived {n} message{s}"),
                    Action::Move(folder) => format!("Moved {n} message{s} to {}", views::folder_title(folder, Role::Other, delimiter)),
                    _ => format!("Moved {n} message{s} to Trash"),
                };
            }
            None => self.change(source, serial, index, id, action.clone()),
        }
        if action.removes() {
            // The message left its folder: its tab goes, and triage goes on with the one that took
            // its place in the list.
            let was_open = self.message == Some(id);
            self.tabs.retain(|t| t.message.id != id);
            self.hits.retain(|(_, h)| h.message.id != id);
            // While searching, the list on screen is the results: nothing else is opened.
            if was_open && self.searching() {
                self.in_tab = false;
                self.message = None;
                self.body = None;
            } else if was_open {
                self.in_tab = false;
                self.message = None;
                self.body = None;
                if let Some(next) = pos.and_then(|p| self.messages.get(p).or(self.messages.last())).map(|m| m.id) {
                    self.move_to(next);
                }
            }
        }
    }

    /// The answer for a message sent from the Outbox: gone from it once sent, left in it while there is no
    /// connection, and back among the drafts, with the reason, when the server refused it.
    fn sent_from_outbox(&mut self, serial: u64, draft: drafts::DraftData, result: Result<(), MailError>) {
        let Some(view) = self.view(serial) else { return };
        let key = view.account.key();
        let subject = if draft.subject.trim().is_empty() { "(no subject)".to_owned() } else { draft.subject.trim().to_owned() };
        match result {
            Ok(()) => {
                // A copy may have been kept in the server's Drafts folder before it was sent.
                if let Err(e) = self.forget_draft(serial, &key, &draft.id, true) {
                    self.error = Some(format!("“{subject}” was sent, but it could not be taken out of the Outbox: {e}"));
                }
                self.notice = Some((format!("Sent “{subject}” from the Outbox"), std::time::Instant::now()));
            }
            Err(MailError::Offline(_)) => {}
            Err(e) => {
                let _ = drafts::save(&self.vault, &key, &drafts::DraftData { queued: false, ..draft });
                self.error = Some(format!("Could not send “{subject}”: {e}. It is back in Drafts."));
            }
        }
        self.read_drafts();
    }

    /// Works offline, or online again. Offline, the backends answer "offline" at once, so syncing,
    /// downloads and the Inbox watch stop, and sending and changes wait in their queues. Online, every
    /// account asks its server again, which also sends what waited.
    fn set_work_offline(&mut self, offline: bool) {
        self.work_offline = offline;
        for view in &mut self.accounts {
            if let (Some(source), Some(sender)) = (&view.source, &view.sender) {
                source.set_offline(offline);
                sender.set_offline(offline);
            }
            if offline {
                view.watch_stop.store(true, std::sync::atomic::Ordering::Relaxed);
                view.watch_stop = Arc::new(std::sync::atomic::AtomicBool::new(false)); // for the next watch
                view.watching = false;
                view.progress.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            } else {
                view.offline = None;
                view.progress.cancel.store(false, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if !offline {
            // The server's answer starts downloads, the watch and the Outbox (see `Event::Mailboxes`).
            for (serial, source) in self.accounts.iter().filter_map(|v| Some((v.serial, v.source.clone()?))).collect::<Vec<_>>() {
                self.spawn(async move { Event::Mailboxes(serial, source.mailboxes().await, true) });
            }
            self.refresh();
        }
    }

    /// The server of account `serial` could not be reached: shown as a state, not an error.
    fn went_offline(&mut self, serial: u64, why: String) {
        if let Some(view) = self.view_mut(serial) {
            view.offline = Some(why);
        }
        self.retry_later(serial);
    }

    /// Offline (the server restarting, the network gone): its server is asked again on its own, less
    /// and less often, until it answers; then what waited is sent (see `Event::Mailboxes`).
    fn retry_later(&mut self, serial: u64) {
        let work_offline = self.work_offline;
        let Some(view) = self.view_mut(serial) else { return };
        let Some(source) = view.source.clone().filter(|_| !view.retrying && !work_offline) else { return };
        view.retrying = true;
        let wait = view.retry_wait;
        view.retry_wait = (wait * 2).min(RETRY_MOST);
        self.spawn(async move {
            tokio::time::sleep(wait).await;
            Event::Retried(serial, source.mailboxes().await)
        });
    }

    /// Makes `action` on the server, kept in `in_flight` until it answers.
    fn change(&mut self, source: Arc<ImapSource>, serial: u64, index: usize, id: MessageId, action: Action) {
        self.in_flight.push((serial, index, id, action.clone()));
        self.spawn(async move { Event::Done(serial, index, Some((id, action.clone())), perform(source, id, action).await) });
    }

    /// Sends the Archive or Move to Trash that was waiting for Undo.
    fn send_pending(&mut self) {
        let Some(pending) = self.pending.take() else { return };
        for (serial, index, action, message, _) in pending.items {
            if let Some(source) = self.view(serial).and_then(|v| v.source.clone()) {
                self.change(source, serial, index, message.id, action);
            }
        }
    }

    /// Takes back the last Archive or Move to Trash: nothing reached the server, so the messages only
    /// return to the list, where they were, and the first of them opens again.
    fn undo(&mut self) {
        let Some(pending) = self.pending.take() else { return };
        let first = pending.items.first().map(|(_, _, _, m, _)| m.id);
        for (serial, index, action, message, pos) in pending.items.into_iter().rev() {
            if let Some(mailbox) = self.view_mut(serial).and_then(|v| v.mailboxes.get_mut(index)) {
                mailbox.unread += u32::from(message.unread);
                mailbox.total += 1;
            }
            if self.moved.remove(&message.id).is_some() {
                let to = self.destination(serial, message.id, &action);
                self.shift(serial, to.as_deref(), -1, message.unread);
            }
            let at = pos.min(self.messages.len());
            self.messages.insert(at, message);
        }
        if let Some(id) = first {
            self.move_to(id);
        }
    }

    /// The folder `action` takes message `id` of account `serial` to, as the server will; `None` when
    /// it does not move it.
    fn destination(&self, serial: u64, id: MessageId, action: &Action) -> Option<String> {
        let view = self.view(serial)?;
        let role = |role: Role| view.mailboxes.iter().find(|m| m.role == role).map(|m| m.name.clone());
        match action {
            Action::Trash => role(Role::Trash),
            Action::Spam => role(Role::Junk),
            Action::NotSpam => role(Role::Inbox),
            Action::Move(folder) => Some(folder.clone()),
            Action::Archive => {
                let base = if view.account.archive.is_empty() { role(Role::Archive)? } else { view.account.archive.clone() };
                let year = if view.account.archive_by_year { self.archive.year_of(id).ok() } else { None };
                Some(match (year, view.delimiter()) {
                    (Some(year), Some(delimiter)) => format!("{base}{delimiter}{year}"),
                    _ => base,
                })
            }
            _ => None,
        }
    }

    /// Adds `by` messages to folder `folder` of account `serial`, unread ones to its unread count too.
    fn shift(&mut self, serial: u64, folder: Option<&str>, by: i32, unread: bool) {
        if let Some(folder) = folder
            && let Some(mailbox) = self.view_mut(serial).and_then(|v| v.mailboxes.iter_mut().find(|m| m.name == folder))
        {
            mailbox.total = mailbox.total.saturating_add_signed(by);
            if unread {
                mailbox.unread = mailbox.unread.saturating_add_signed(by);
            }
        }
    }

    /// `action` takes message `id` somewhere else while it is still moving, listed in the folder it
    /// goes to: the move not sent yet (waiting for Undo or a connection) goes there instead, or is
    /// dropped when that is where the message is. Deleting it for good from Trash deletes it from
    /// where it is, where the server can (see [`ImapSource::purges`]).
    fn redirect(&mut self, serial: u64, id: MessageId, action: Action) {
        let Some((to, unread, subject)) = self.moved.get(&id).map(|m| (m.to.clone(), m.summary.unread, m.summary.subject.clone())) else { return };
        let action = match action {
            Action::Erase | Action::Purge if !self.view(serial).and_then(|v| v.source.as_ref()).is_some_and(|s| s.purges()) => {
                self.notice = Some((format!("“{subject}” is still on its way to Trash: try again in a moment"), std::time::Instant::now()));
                return;
            }
            Action::Erase => Action::Purge,
            other => other,
        };
        let waiting = self.pending.as_ref().and_then(|p| p.items.iter().position(|i| i.3.id == id));
        let offline = self.offline_changes.iter().position(|c| c.2 == id && c.3.removes());
        let next = self.destination(serial, id, &action);
        let here = self.archive.locate(id).ok().flatten().map(|at| at.folder);
        self.shift(serial, to.as_deref(), -1, unread);
        let back = next.is_some() && next == here;
        if back {
            self.shift(serial, here.as_deref(), 1, unread);
            self.moved.remove(&id);
        } else {
            self.shift(serial, next.as_deref(), 1, unread);
            if let Some(moving) = self.moved.get_mut(&id) {
                moving.to = next;
            }
        }
        match (waiting, offline) {
            (Some(at), _) => {
                let items = &mut self.pending.as_mut().expect("found in it").items;
                if back { drop(items.remove(at)) } else { items[at].2 = action }
                if items.is_empty() {
                    self.pending = None;
                }
            }
            (None, Some(at)) => {
                if back { drop(self.offline_changes.remove(at)) } else { self.offline_changes[at].3 = action }
                self.save_offline();
            }
            (None, None) => {}
        }
        // It leaves the folder it was going to, shown now.
        self.messages.retain(|m| m.id != id);
        self.tabs.retain(|t| t.message.id != id);
        if self.message == Some(id) {
            (self.message, self.body, self.in_tab) = (None, None, false);
        }
    }

    /// The folders being emptied and what moves not confirmed by the server change, for account
    /// `serial`'s counts: see [`actions::with_unconfirmed`].
    fn with_unconfirmed(&self, serial: u64, mailboxes: &mut [Mailbox]) {
        let waiting = self.pending.iter().flat_map(|p| &p.items).map(|(s, _, action, m, _)| (*s, m.id, action));
        let sent = self.in_flight.iter().chain(&self.offline_changes).map(|(s, _, id, action)| (*s, *id, action));
        let moves = waiting.chain(sent).filter(|(s, _, action)| *s == serial && action.removes()).map(|(_, id, action)| {
            (self.archive.locate(id).ok().flatten().map(|at| at.folder), self.destination(serial, id, action), self.moved.get(&id).is_some_and(|m| m.summary.unread))
        });
        actions::with_unconfirmed(mailboxes, moves, |name| self.emptying.contains(&(serial, name.to_owned())));
    }

    /// "1,240 messages · 3 unread · 980 stored offline" for the folder being shown.
    fn folder_summary(&self) -> Option<String> {
        if self.unified && !self.searching() {
            let inboxes: Vec<&Mailbox> = self.shown().iter().filter_map(|(s, i)| self.view(*s)?.mailboxes.get(*i)).collect();
            let total = inboxes.iter().map(|m| m.total).sum::<u32>().max(self.messages.len() as u32);
            let unread: u32 = inboxes.iter().map(|m| m.unread).sum();
            let held = self.held();
            if self.show_suspicious {
                return Some(format!("Suspicious, every account  ·  {held} held  ·  nothing moved on the server"));
            }
            let mut parts = vec![self.unified_label(), format!("{} message{}", views::thousands(total), if total == 1 { "" } else { "s" })];
            if unread > 0 {
                parts.push(format!("{} unread", views::thousands(unread)));
            }
            if held > 0 {
                parts.push(format!("{held} held as suspicious"));
            }
            if self.checking {
                parts.push("checking for spam…".to_owned());
            }
            return Some(parts.join("  ·  "));
        }
        let (serial, index) = self.selected?;
        let view = self.view(serial)?;
        let folder = view.mailboxes.get(index)?;
        if self.searching() {
            let server = if self.server_seq == self.search_seq && self.server_progress.is_empty() { "  ·  here and on the server" } else { "" };
            return Some(format!("{} result{}{server}", views::thousands(self.hits.len() as u32), if self.hits.len() == 1 { "" } else { "s" }));
        }
        let total = folder.total.max(self.messages.len() as u32);
        let mut parts = vec![format!("{} message{}", views::thousands(total), if total == 1 { "" } else { "s" })];
        if folder.unread > 0 {
            parts.push(format!("{} unread", views::thousands(folder.unread)));
        }
        if folder.stored > 0 && view.account.keep != Keep::Opened {
            parts.push(format!("{} stored offline", views::thousands(folder.stored)));
        }
        let held = if folder.role == Role::Inbox { self.held() } else { 0 };
        let checking = self.checking && folder.role == Role::Inbox;
        if self.show_suspicious {
            parts = vec![format!("{held} held as suspicious  ·  nothing moved on the server")];
        } else if held > 0 {
            parts.push(format!("{held} held as suspicious"));
        }
        if checking {
            parts.push("checking for spam…".to_owned());
        }
        if (self.messages.len() as u32) < total {
            parts.push(if self.syncing > 0 { "loading older mail".to_owned() } else { format!("newest {} loaded", views::thousands(self.messages.len() as u32)) });
        }
        Some(parts.join("  ·  "))
    }

    /// The messages of the folder being shown, in list order (none while a search is showing).
    fn visible(&self) -> Vec<&MessageSummary> {
        if self.searching() {
            return Vec::new();
        }
        // Filtering and ordering a big folder takes tens of milliseconds: worked out again only when
        // something it depends on changed, which a hash of those finds in a fraction of that.
        let key = self.visible_key();
        if let Some((kept, order)) = &*self.visible_order.borrow()
            && *kept == key
        {
            return order.iter().filter_map(|&i| self.messages.get(i)).collect();
        }
        let shown = self.compute_visible();
        let index: std::collections::HashMap<MessageId, usize> = self.messages.iter().enumerate().map(|(i, m)| (m.id, i)).collect();
        *self.visible_order.borrow_mut() = Some((key, shown.iter().filter_map(|m| index.get(&m.id).copied()).collect()));
        shown
    }

    /// Everything that decides which messages the list shows and in what order; see [`Self::visible`].
    fn visible_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let holding = self.holding();
        for m in &self.messages {
            (m.id, m.timestamp, m.pinned).hash(&mut h);
            if holding {
                self.screening.get(&m.id).map(|s| s.place == screen::Place::Spam).hash(&mut h);
            }
        }
        (self.messages.len(), self.screening.len(), self.origin.len(), self.sent.len(), self.conversations.key()).hash(&mut h);
        (self.sort(), self.show_suspicious, holding, self.threaded()).hash(&mut h);
        h.finish()
    }

    fn compute_visible(&self) -> Vec<&MessageSummary> {
        // The Inbox leaves out what is held as suspicious, once the checks have run; until then it shows
        // everything, and the suspicious view nothing.
        // shortcut: a kept verdict does not see a sender become known (or a rule change) until the Inbox
        // is checked in full from its menu; and new mail shows for a moment before its check, which
        // checking at sync, in the background, would avoid.
        // Per account: in All inboxes one Inbox may be checked before another.
        let screened: std::collections::HashSet<u64> = if self.holding() { self.screening.keys().filter_map(|id| self.origin.get(id).copied()).collect() } else { Default::default() };
        let checked = |m: &MessageSummary| self.origin.get(&m.id).is_some_and(|s| screened.contains(s));
        let want = if self.show_suspicious { screen::Place::Spam } else { screen::Place::Inbox };
        let threaded = self.threaded();
        let mut shown = std::collections::HashSet::new();
        let list = self.messages
            .iter()
            .filter(|m| if checked(m) { self.screening.get(&m.id).is_some_and(|s| s.place == want) } else { !self.show_suspicious })
            // Newest first, so a conversation's row is its latest message here.
            .filter(|m| !threaded || self.conversations.number(m.id).is_none_or(|n| shown.insert(n)))
            .collect::<Vec<_>>();
        // Pinned first, then in the folder's order; by date a conversation goes by its latest message,
        // the user's replies from Sent included, as threaded clients order them.
        let latest = self.conversation_dates();
        ordered(list, self.sort(), |m| (m, latest.get(&m.id).map_or(m.timestamp, |l| l.0)))
    }

    /// What the list shows when it is every account's folder together: "All inboxes", "Sent, every account".
    fn unified_label(&self) -> String {
        match self.unified_role {
            Role::Inbox => "All inboxes".to_owned(),
            role => format!("{}, every account", role_title(role)),
        }
    }

    /// Where the order of the list shown is kept: its folder's, or that of All inboxes or Spam of every account.
    fn sort_key(&self) -> Option<String> {
        if self.unified {
            return Some(Settings::sort_key("every account", role_title(self.unified_role)));
        }
        let (serial, index) = self.selected?;
        let view = self.view(serial)?;
        Some(Settings::sort_key(&view.account.key(), &view.mailboxes.get(index)?.name))
    }

    fn sort(&self) -> Sort {
        self.sort_key().map_or_else(Sort::default, |key| self.settings.sort_of(&key))
    }

    /// The height of a row of the message list: a card, or a table's row at the chosen density.
    fn list_row_h(&self) -> f32 {
        match self.settings.list_layout {
            ListLayout::Cards => views::MESSAGE_ROW_H,
            ListLayout::Table => theme::row_height(self.settings.density),
        }
    }

    /// The list shown has its newest messages at the bottom.
    fn oldest_first(&self) -> bool {
        let sort = self.sort();
        sort.by == SortBy::Date && sort.ascending
    }

    /// Orders the list shown by `sort`, and remembers it for its folder.
    fn set_sort(&mut self, sort: Sort) {
        let Some(key) = self.sort_key() else { return };
        if sort == Sort::default() {
            self.settings.sorts.remove(&key);
        } else {
            self.settings.sorts.insert(key, sort);
        }
        self.save_settings();
        self.hits = ordered(std::mem::take(&mut self.hits), sort, |(_, h)| (&h.message, h.message.timestamp));
        // The open message stays in view; with none, the list starts where its newest are.
        match self.message.and_then(|id| self.listed().iter().position(|i| *i == id)) {
            Some(row) => self.list_reveal = Some(row),
            None => self.list_to_end = self.oldest_first(),
        }
    }

    /// For each conversation's row message, when threaded: the time and date text of its latest
    /// message, from the folder or from Sent.
    fn conversation_dates(&self) -> std::collections::HashMap<MessageId, (i64, String)> {
        if !self.threaded() {
            return Default::default();
        }
        let all: std::collections::HashMap<MessageId, &MessageSummary> = self.messages.iter().chain(&self.sent).map(|m| (m.id, m)).collect();
        self.messages
            .iter()
            .filter_map(|m| {
                let last = all.get(self.conversations.members(m.id).last()?)?;
                Some((m.id, (last.timestamp, last.received.clone())))
            })
            .collect()
    }

    /// The Inbox is shown and suspicious mail is held apart from it.
    fn holding(&self) -> bool {
        self.settings.hold_suspicious && self.role() == Role::Inbox && (self.unified || self.selected.is_none_or(|(s, _)| s != LOCAL_SERIAL))
    }

    /// Checks, in the background, the messages of the Inbox just loaded that have no verdict yet. A
    /// verdict is kept in the archive and stays until a mark changes it or a full check is asked for,
    /// so only new mail is ever checked.
    fn screen_inbox(&mut self, serial: u64, index: usize) {
        if !self.holding() {
            return;
        }
        let Some(view) = self.view(serial) else { return };
        let (Some(source), account) = (view.source.clone(), view.account.clone()) else { return };
        // The verdicts kept from before came with the list (see `list`), read off the window's thread.
        self.move_marked_spam();
        let mine = |id: &MessageId| self.origin.get(id) == Some(&serial);
        let fresh: Vec<MessageSummary> = self.messages.iter().filter(|m| mine(&m.id) && !self.screening.contains_key(&m.id)).cloned().collect();
        if fresh.is_empty() {
            return;
        }
        // Mail already held is part of the campaigns the new mail is compared with.
        let held: Vec<MessageSummary> = self.messages.iter().filter(|m| mine(&m.id) && self.screening.get(&m.id).is_some_and(|s| s.place == screen::Place::Spam)).cloned().collect();
        let own: Vec<String> = self.accounts.iter().map(|v| v.account.address().to_owned()).collect();
        let (archive, settings, cache) = (self.archive.clone(), self.settings.clone(), self.known.clone());
        self.checking = true;
        self.spawn(async move {
            // New mail to check: what the account knows now, kept for the messages opened next.
            let verdicts = cache.load(&archive, &account, &own, &settings).and_then(|known| {
                let verdicts: std::collections::HashMap<MessageId, screen::Screened> = fresh.iter().map(|m| m.id).zip(screen::screen_all(&source, &known, &settings, &source.auth_server(), &fresh, &held)).collect();
                archive.set_verdicts(&kept(&verdicts))?;
                Ok(verdicts)
            });
            Event::Screened(serial, index, verdicts)
        });
    }

    /// Mail from senders the user marked as spam goes to the server's Spam folder, as the mark promised,
    /// rather than waiting under Suspicious for a verdict already given.
    fn move_marked_spam(&mut self) {
        let ids: Vec<MessageId> = self.messages.iter().filter(|m| self.screening.get(&m.id).is_some_and(|s| s.place == screen::Place::Spam && self.settings.mark_of(&s.key) == Some(false))).map(|m| m.id).collect();
        for id in ids {
            self.act(id, Action::Spam);
        }
    }

    /// Messages of the Inbox being shown that are held as suspicious. Counted from the messages listed,
    /// not from the verdicts: a verdict outlives its message moved or deleted meanwhile.
    fn held(&self) -> usize {
        self.messages.iter().filter(|m| self.screening.get(&m.id).is_some_and(|s| s.place == screen::Place::Spam)).count()
    }

    /// Checks the whole Inbox being shown again, after the setting or a mark was forgotten, or when
    /// asked from its menu: the kept verdicts are dropped first.
    fn rescreen(&mut self) {
        for (serial, index) in self.shown() {
            if let Some(view) = self.view(serial)
                && let Some(folder) = view.mailboxes.get(index)
                && let Err(e) = self.archive.clear_verdicts(&view.account.key(), &folder.name)
            {
                self.error = Some(format!("Could not reset the spam checks: {e}"));
            }
        }
        self.screening.clear();
        self.show_suspicious &= self.settings.hold_suspicious;
        for (serial, index) in self.shown() {
            self.screen_inbox(serial, index);
        }
    }

    /// The user marked the senders (or organisations) `keys` as not spam or spam: remembered, and applied
    /// to the list at once.
    fn mark_senders(&mut self, keys: &[String], not_spam: bool) {
        let mut changed = std::collections::HashMap::new();
        for key in keys {
            self.settings.set_mark(key, Some(not_spam));
            for (id, s) in self.screening.iter_mut().filter(|(_, s)| s.key == *key) {
                s.mark(not_spam);
                changed.insert(*id, s.clone());
            }
        }
        self.save_settings();
        if let Err(e) = self.archive.set_verdicts(&kept(&changed)) {
            self.error = Some(format!("Could not keep the change to the spam checks: {e}"));
        }
    }

    /// Keeps these messages as training examples of spam (or not), with the text they have now: they
    /// count at once, and still after they move or the server empties its Spam folder.
    fn learn(&mut self, ids: &[MessageId], spam: bool) {
        for id in ids {
            let account = self.serial_of(*id).and_then(|s| self.view(s)).map(|v| v.account.key());
            if let (Some(account), Some(m)) = (account, self.summary_of(*id).cloned()) {
                self.keep_examples(&account, &[m], spam);
            }
        }
    }

    /// Keeps `messages` as examples for the spam checks to learn from, whatever happens to them later.
    fn keep_examples(&mut self, account: &str, messages: &[MessageSummary], spam: bool) {
        for m in messages {
            // A message without a Message-ID is told apart by sender and subject.
            let id = if m.message_id.is_empty() { format!("{}|{}", m.address, m.subject) } else { m.message_id.clone() };
            let (text, domain) = screen::example(m);
            self.known.forget();
            if let Err(e) = self.archive.add_example(account, &id, spam, &text, &domain) {
                self.error = Some(format!("Could not keep this for the spam checks to learn: {e}"));
            }
        }
    }

    /// These Inbox messages are spam: their senders are marked, they are kept as examples, and they
    /// move to the server's Spam folder, where other devices and the server's own filter learn it too.
    fn move_to_spam(&mut self, ids: &[MessageId]) {
        let mut keys: Vec<String> = ids.iter().filter_map(|id| self.summary_of(*id)).map(|m| screen::sender_key(&m.address)).collect();
        keys.sort();
        keys.dedup();
        self.mark_senders(&keys, false);
        self.learn(ids, true);
        for id in ids {
            self.act(*id, Action::Spam);
        }
    }

    /// Applies a spam correction to message `id`, from the reader, its row or the keyboard.
    fn correct(&mut self, id: MessageId, choice: Correction) {
        let Some(key) = self.summary_of(id).map(|m| screen::sender_key(&m.address)) else { return };
        match choice {
            Correction::NotSpam => {
                self.mark_senders(&[key], true);
                self.learn(&[id], false);
            }
            // The sender's other mail here goes too: the mark is about the sender.
            Correction::Spam => {
                let ids: Vec<MessageId> = self.messages.iter().filter(|m| screen::sender_key(&m.address) == key).map(|m| m.id).collect();
                self.move_to_spam(&ids);
            }
            Correction::OutOfSpam => self.not_spam(id),
        }
    }

    /// The correction a message of the folder being shown offers, if any, with the check that
    /// failed: none for mail from known senders.
    fn correction(&self, id: MessageId) -> Option<(Correction, Option<&str>)> {
        match self.role_of(id) {
            Role::Junk => Some((Correction::OutOfSpam, None)),
            Role::Inbox if self.settings.hold_suspicious => self.screening.get(&id).and_then(|s| {
                let warning = s.findings.first().map(|f| f.text.as_str());
                match s.place {
                    screen::Place::Spam => Some((Correction::NotSpam, warning.or(Some(s.why.as_str())))),
                    screen::Place::Inbox if s.new_sender => Some((Correction::Spam, warning)),
                    screen::Place::Inbox => None,
                }
            }),
            _ => None,
        }
    }

    /// Trusts the sender (or organisation) of message `id`: its mail reaches the Inbox from now on, unless
    /// the server says it is forged, and this message counts as an example of wanted mail.
    fn trust(&mut self, id: MessageId) {
        let Some(key) = self.summary_of(id).map(|m| screen::sender_key(&m.address)) else { return };
        self.mark_senders(std::slice::from_ref(&key), true);
        self.learn(&[id], false);
        self.notice = Some((format!("Trusted {}", key.trim_start_matches('@')), std::time::Instant::now()));
    }

    /// A message of the Spam folder is not spam: its sender is marked so, and it goes back to the Inbox.
    fn not_spam(&mut self, id: MessageId) {
        let Some(key) = self.summary_of(id).map(|m| screen::sender_key(&m.address)) else { return };
        self.mark_senders(&[key], true);
        self.learn(&[id], false);
        self.act(id, Action::NotSpam);
    }

    fn searching(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// Ends the search shown: the folder it was over comes back (see [`Self::run_search`]).
    fn close_search(&mut self) {
        self.query.clear();
        self.search_opened = None;
    }

    /// Runs saved search `i` again, wherever its query says (everywhere when it names no folder).
    fn open_saved_search(&mut self, i: usize) {
        let Some(search) = self.settings.saved_searches.get(i) else { return };
        (self.query, self.search_opened) = (search.query.clone(), Some(search.name.clone()));
        self.search_scope = Scope::Everywhere;
        self.section = Section::Mail;
        self.show_suspicious = false;
    }

    /// The query to save for the search shown: limited to the folder shown, that folder is written into
    /// it (in:…), so it looks there again. shortcut: the scope of one account has no operator and is
    /// saved as everywhere; add an account: operator if that is missed.
    fn query_to_save(&self) -> String {
        let query = self.query.trim();
        if self.search_scope != Scope::Folder || names_folder(query) || self.local.is_some() {
            return query.to_owned();
        }
        let folder = if self.unified {
            in_word(self.unified_role, "")
        } else {
            self.selected.and_then(|(s, i)| self.view(s)?.mailboxes.get(i).cloned()).and_then(|m| in_word(m.role, &m.name))
        };
        folder.map_or_else(|| query.to_owned(), |f| in_folder(query, &f).trim_end().to_owned())
    }

    /// "Save search" and "Rename": asks the name, then keeps the search or renames it.
    fn saved_search_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(mut form) = self.naming_search.take() else { return };
        let (mut save, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("saved_search")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH);
            ui.heading(if form.index.is_some() { "Rename saved search" } else { "Save search" });
            ui.label(RichText::new("Shown under Saved searches in the sidebar; opening it searches again, so it always shows the mail of now.").color(t.text_dim));
            ui.add_space(12.0);
            form_grid(ui, "saved_search_form", |ui| {
                ui.label("Name");
                let field = ui.add(field(&mut form.name).hint_text("Unread from the team"));
                if ui.memory(|m| m.focused().is_none()) {
                    field.request_focus();
                }
                ui.end_row();
                ui.label("Search");
                ui.label(RichText::new(&form.query).color(t.text_dim));
                ui.end_row();
            });
            ui.add_space(12.0);
            let ready = !form.name.trim().is_empty();
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                let label = if form.index.is_some() { "Rename" } else { "Save" };
                save = views::primary_button(ui, t, label, ready).on_disabled_hover_text("Type a name first").clicked() || (ready && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                cancel = ui.button("Cancel").clicked();
            });
        });
        if save {
            let search = beavermail_core::SavedSearch { name: form.name.trim().to_owned(), query: form.query };
            match form.index.filter(|i| *i < self.settings.saved_searches.len()) {
                Some(i) => self.settings.saved_searches[i] = search,
                None => self.settings.saved_searches.push(search),
            }
            self.save_settings();
        } else if !cancel && !modal.should_close() {
            self.naming_search = Some(form);
        }
    }

    /// Opens the "Folders" dialog of an account.
    fn choose_folders(&mut self, serial: u64) {
        if let Some(view) = self.view(serial) {
            self.choosing_folders = Some(ChoosingFolders { serial, hidden: view.account.hidden_folders.clone(), filter: String::new(), confirm: false });
        }
    }

    /// "Folders": which folders of the account are shown and downloaded here. Saved at once on OK.
    fn folders_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(mut form) = self.choosing_folders.take() else { return };
        let Some(view) = self.view(form.serial) else { return };
        // The server's full list, hidden folders included; before it is asked, the ones shown.
        let mut server = view.source.as_ref().map(|s| s.server_folders()).unwrap_or_default();
        if server.is_empty() {
            server = view.mailboxes.iter().map(|m| (m.name.clone(), m.role, m.delimiter)).collect();
        }
        let address = view.account.address().to_owned();
        let unchanged = form.hidden == view.account.hidden_folders;
        let source = view.source.clone();
        let no_subscriptions = source.as_ref().is_some_and(|s| s.no_subscriptions());
        let (mut save, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("choose_folders")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH);
            ui.heading("Folders");
            ui.label(RichText::new(format!("Ticked folders of {address} are shown and downloaded here, and subscribed to on the server, so other apps that follow subscriptions show the same. The others stay on the server; their mail is removed from this computer, and downloaded again once ticked.")).color(t.text_dim));
            ui.add_space(12.0);
            ui.add(field(&mut form.filter).hint_text("Show folders that contain"));
            ui.add_space(8.0);
            let needle = form.filter.trim().to_lowercase();
            // In the sidebar's order and nesting.
            let boxes: Vec<beavermail_core::Mailbox> = server.iter().map(|(name, role, delimiter)| beavermail_core::Mailbox { name: name.clone(), unread: 0, role: *role, total: 0, stored: 0, delimiter: *delimiter }).collect();
            let mut toggled = None;
            egui::ScrollArea::vertical().max_height(320.0).auto_shrink([false, true]).show(ui, |ui| {
                for (i, depth) in views::folder_tree(&boxes) {
                    let (name, role, separator) = &server[i];
                    let title = views::folder_title(name, *role, *separator);
                    if !needle.is_empty() && !title.to_lowercase().contains(&needle) {
                        continue;
                    }
                    let others: Vec<String> = form.hidden.iter().filter(|h| *h != name).cloned().collect();
                    let inside = beavermail_imap::hidden_by(name, *separator, &others);
                    let mut on = !form.hidden.contains(name) && !inside;
                    ui.horizontal(|ui| {
                        ui.add_space(if needle.is_empty() { depth as f32 * 18.0 } else { 0.0 });
                        let check = ui.add_enabled(*role == Role::Other && !inside, egui::Checkbox::new(&mut on, title));
                        let check = if *role != Role::Other { check.on_disabled_hover_text("Always shown: BeaverMail uses this folder") } else { check.on_disabled_hover_text("Hidden with the folder it is in") };
                        if check.changed() {
                            toggled = Some((name.clone(), on, *separator));
                        }
                    });
                }
            });
            if let Some((name, on, separator)) = toggled {
                // Hiding a folder takes its subfolders: their own entries are no longer needed.
                let this = [name.clone()];
                form.hidden.retain(|h| !beavermail_imap::hidden_by(h, separator, &this));
                if !on {
                    form.hidden.push(name);
                }
            }
            ui.add_space(12.0);
            if form.confirm {
                ui.label(RichText::new("This server lists no subscribed folders yet. Saving subscribes to every ticked folder, so other apps that show only subscribed folders start showing them too.").color(t.danger));
                ui.add_space(8.0);
            }
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                save = views::primary_button(ui, t, if form.confirm { "Subscribe" } else { "OK" }, true).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if save && !unchanged && no_subscriptions && !form.confirm {
            form.confirm = true;
            self.choosing_folders = Some(form);
        } else if save {
            if let (false, Some(source)) = (unchanged, source) {
                let serial = form.serial;
                self.spawn(async move { Event::Subscribed(serial, source.set_subscriptions(&form.hidden).await) });
            }
        } else if !cancel && !modal.should_close() {
            self.choosing_folders = Some(form);
        }
    }

    /// Saves here the folders the server's subscriptions hid, for a start without a connection.
    fn keep_hidden_folders(&mut self, serial: u64) {
        let Some(at) = self.accounts.iter().position(|v| v.serial == serial) else { return };
        let Some(hidden) = self.accounts[at].source.as_ref().map(|s| s.hidden()) else { return };
        if hidden == self.accounts[at].account.hidden_folders {
            return;
        }
        let mut all: Vec<Account> = self.accounts.iter().map(|v| v.account.clone()).collect();
        all[at].hidden_folders = hidden.clone();
        match store::save(&all) {
            Ok(()) => self.accounts[at].account.hidden_folders = hidden,
            Err(e) => self.error = Some(format!("Could not save the folders: {e}")),
        }
    }

    /// Asks every account's archive for the query typed in the search box.
    fn run_search(&mut self) {
        self.searched.clone_from(&self.query);
        self.search_seq += 1;
        self.stop_server_search();
        if self.query.trim().is_empty() {
            self.hits.clear();
            self.search_scope = Scope::Folder;
            return;
        }
        let seq = self.search_seq;
        for (serial, source, query) in self.search_targets() {
            self.spawn(async move { Event::Found(seq, serial, source.search(&query, 200).await) });
        }
    }

    /// Asks the servers too, for the search shown, as the archive was asked.
    fn search_server(&mut self) {
        let seq = self.search_seq;
        self.server_seq = seq;
        for (serial, source, query) in self.search_targets() {
            let progress = Arc::new(Progress::default());
            self.server_progress.push((serial, progress.clone()));
            let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
            self.spawn(async move {
                let found = move |hits| {
                    let _ = tx.send(Event::FoundOnServer(seq, serial, hits));
                    ctx.request_repaint();
                };
                Event::ServerSearched(seq, serial, source.search_server(&query, 100, &progress, &found).await)
            });
        }
    }

    /// Stops asking the servers; what they found so far stays.
    fn stop_server_search(&mut self) {
        for (_, progress) in self.server_progress.drain(..) {
            progress.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.server_seq = 0;
    }

    /// The servers being searched: the folder asked now, as the sidebar names it, and the folders
    /// asked so far and in all, every account's together.
    fn server_searching(&self) -> (String, u32, u32) {
        let load = |n: &std::sync::atomic::AtomicU32| n.load(std::sync::atomic::Ordering::Relaxed);
        let (done, total) = self.server_progress.iter().fold((0, 0), |(d, t), (_, p)| (d + load(&p.done), t + load(&p.total)));
        let folder = self.server_progress.iter().find_map(|(serial, p)| {
            let name = p.activity();
            let m = self.view(*serial).and_then(|v| v.mailboxes.iter().find(|m| m.name == name));
            (!name.is_empty()).then(|| m.map_or_else(|| name.clone(), |m| views::folder_path(&m.name, m.role, m.delimiter)))
        });
        (folder.unwrap_or_default(), done, total)
    }

    /// How much of the mail is on this computer, the least kept of any account.
    fn kept_here(&self) -> &'static str {
        match self.accounts.iter().map(|v| v.account.keep).max_by_key(|k| *k as u8) {
            Some(Keep::Opened) => "Only the messages you opened are on this computer",
            Some(Keep::Month) => "Only the last 30 days of mail are on this computer",
            Some(Keep::Year) => "Only the last 12 months of mail are on this computer",
            _ => "Searched the mail on this computer",
        }
    }

    /// The accounts to search for the query in the box, each with the query it is asked.
    fn search_targets(&self) -> Vec<(u64, Arc<ImapSource>, String)> {
        let query = label_keywords(self.query.trim());
        // Where the labels under the box say (the folder shown: every account's, in All inboxes), unless
        // the query names a folder itself: "in:all" is everywhere.
        let named = names_folder(&query);
        let scope = if named { Scope::Everywhere } else { self.search_scope };
        let shown: std::collections::HashMap<u64, String> =
            if scope != Scope::Folder || self.local.is_some() { Default::default() } else { self.shown().into_iter().filter_map(|(s, i)| Some((s, self.view(s)?.mailboxes.get(i)?.name.clone()))).collect() };
        let only = self.selected.map(|(s, _)| s).filter(|_| scope == Scope::Account && !self.unified);
        self.accounts
            .iter()
            .chain(self.here.as_ref())
            .filter(|v| only.is_none_or(|s| s == v.serial))
            .filter_map(|v| {
                let query = match shown.get(&v.serial) {
                    Some(folder) => format!("{query} in:\"{folder}\""),
                    None if shown.is_empty() => query.clone(),
                    None => return None,
                };
                Some((v.serial, v.source.clone()?, query))
            })
            .collect()
    }

    /// The labels under the search box, as (where, label, what it means): the folder shown, its
    /// account (not in All inboxes, which is every account's), and everywhere.
    fn scopes(&self) -> Vec<(Scope, String, &'static str)> {
        let folder = if self.unified {
            Some(self.unified_label())
        } else {
            self.selected.and_then(|(s, i)| {
                let view = self.view(s)?;
                let m = view.mailboxes.get(i)?;
                Some(views::folder_title(&m.name, m.role, m.delimiter))
            })
        };
        let on_computer = self.selected.is_some_and(|(s, _)| s == LOCAL_SERIAL);
        let account = self.selected.filter(|_| !self.unified).and_then(|(s, _)| self.view(s)).map(|v| if on_computer { "Folders on this computer".to_owned() } else { v.account.address().to_owned() });
        let mut out = Vec::new();
        if let Some(folder) = folder {
            out.push((Scope::Folder, folder, "Only the folder shown"));
        }
        if let Some(account) = account.filter(|_| self.accounts.len() > 1 || on_computer) {
            out.push((Scope::Account, account, if on_computer { "Every folder on this computer" } else { "Every folder of this account" }));
        }
        out.push((Scope::Everywhere, if self.accounts.len() > 1 { "Everywhere".to_owned() } else { "All folders".to_owned() }, "Every folder of every account, but Spam and Trash (in:all looks there too)"));
        out
    }

    /// The folders `in:` can name, as (what it takes, the folder as read, where): the usual ones once,
    /// by what they are ("in:sent", each account's whatever its server calls it), then the others by
    /// name with their account when there are several. A name two accounts share is one entry: `in:`
    /// means it in both.
    fn search_folders(&self) -> Vec<(String, String, Option<String>)> {
        let several = self.accounts.len() > 1;
        let mut out: Vec<(String, String, Option<String>)> = beavermail_store::ROLE_WORDS
            .iter()
            .filter(|(_, role)| self.accounts.iter().any(|v| v.mailboxes.iter().any(|m| m.role == *role)))
            .map(|(word, _)| (word.to_string(), format!("{}{}", word[..1].to_uppercase(), &word[1..]), several.then(|| "every account".to_owned())))
            .collect();
        let roles = out.len();
        for view in &self.accounts {
            let mut folders: Vec<&Mailbox> = view.mailboxes.iter().filter(|m| m.role == Role::Other).collect();
            folders.sort_by_key(|m| m.name.to_lowercase());
            for m in folders {
                match out[roles..].iter_mut().find(|(n, ..)| *n == m.name) {
                    Some(seen) => seen.2 = None,
                    None => out.push((m.name.clone(), views::folder_path(&m.name, m.role, m.delimiter), several.then(|| view.account.address().to_owned()))),
                }
            }
        }
        out
    }

    /// A search result was clicked: show its folder with the message open.
    /// Shows a search result where it is, without leaving the search: its folder need not be the one shown.
    /// Opens a message in a tab of its own from section `from`, to go back there when the tab is closed.
    fn open_from(&mut self, from: Section, serial: u64, hit: &Hit) {
        // From Mail itself it opens as any message does there, with nothing to go back to.
        let elsewhere = from != Section::Mail;
        self.section = Section::Mail;
        self.open_hit(serial, hit, elsewhere);
        self.return_to = elsewhere.then_some((hit.message.id, from));
    }

    fn open_hit(&mut self, serial: u64, hit: &Hit, pin: bool) {
        let Some(role) = self.view(serial).and_then(|v| v.mailboxes.iter().find(|m| m.name == hit.folder)).map(|m| m.role) else { return };
        self.open(tabs::Tab { serial, message: hit.message.clone(), role, pinned: pin, source: false, opened: 0 });
    }

    /// Asks the server again for the selected folder and its account's folder list.
    fn refresh(&mut self) {
        for (serial, index) in self.shown() {
            let Some(view) = self.view(serial) else { continue };
            let (Some(source), Some(mailbox)) = (view.source.clone(), view.mailboxes.get(index)) else { continue };
            let name = mailbox.name.clone();
            let folders = source.clone();
            self.spawn(async move { Event::Mailboxes(serial, folders.mailboxes().await, true) });
            self.start_sync(serial, index, source, name);
            self.start_download(serial);
        }
    }

    /// Accounts that can send, as (serial, address).
    fn senders(&self) -> Vec<(u64, String)> {
        self.accounts.iter().filter(|v| v.sender.is_some()).map(|v| (v.serial, v.account.address().to_owned())).collect()
    }

    /// Opens the compose window from the selected account, or the first one that can send.
    fn new_message(&mut self) {
        self.new_message_to("");
    }

    /// Opens the compose window addressed to `to` (a list item, or nothing).
    fn new_message_to(&mut self, to: &str) {
        if self.compose.is_some() {
            return;
        }
        let senders = self.senders();
        // The account of the folder shown, or in All inboxes the open message's.
        let shown = self.selected.map(|(s, _)| s).or_else(|| self.message.and_then(|id| self.serial_of(id)));
        let from = shown.filter(|s| senders.iter().any(|(x, _)| x == s)).or_else(|| senders.first().map(|(s, _)| *s));
        let signature = from.and_then(|f| self.view(f)).map(|v| v.account.signature.clone()).unwrap_or_default();
        self.start_compose(from.map(|f| compose::Compose::new(f).with_signature(&signature).with_to(to)));
    }

    /// Shows a compose window, remembering which account's drafts it belongs to.
    fn start_compose(&mut self, compose: Option<compose::Compose>) {
        if let Some(c) = &compose {
            // Fresh for each message, ranked for its account; the user's own addresses are not suggested.
            let (archive, key) = (self.archive.clone(), self.view(c.from).map(|v| v.account.key()).unwrap_or_default());
            let own: Vec<String> = self.accounts.iter().map(|v| v.account.address().to_lowercase()).collect();
            self.spawn(async move { Event::Contacts(archive.contacts(&key).map(|all| all.into_iter().filter(|c| !own.contains(&c.address)).collect())) });
        }
        self.compose = compose.map(|mut c| {
            c.key = self.view(c.from).map(|v| v.account.key()).unwrap_or_default();
            c
        });
    }

    /// Files dropped onto the main window start a new message with them attached.
    fn drop_files_on_the_app(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let free = self.compose.is_none() && self.form.is_none() && !self.show_settings && !self.locked() && !self.senders().is_empty();
        if !free {
            return;
        }
        if compose::hovering_files(ctx) {
            compose::drop_hint(ctx, t, ctx.content_rect(), "Drop files to write a new message");
        }
        let files = compose::dropped(ctx);
        if !files.is_empty() {
            self.new_message();
            self.attach_files(files);
        }
    }

    /// Hands the message to the server in the background; the answer comes back as `Event::Sent`.
    fn dispatch_send(&mut self, compose: &mut compose::Compose) {
        if self.send_message(compose) {
            compose.sending = true;
            compose.error = None;
        }
    }

    /// Sends `compose`'s message from its account in the background; false when the account cannot send.
    fn send_message(&mut self, compose: &compose::Compose) -> bool {
        let Some(view) = self.view(compose.from) else { return false };
        let (account, sender, source) = (view.account.clone(), view.sender.clone(), view.source.clone());
        let Some(sender) = sender else { return false };
        let mut message = compose.outgoing(&account.sender_as(&compose.alias), self.settings.rich_outgoing);
        // With a key, it goes out with each message, so people's programs learn it (Autocrypt).
        message.autocrypt = self.own_key(account.address()).and_then(|secret| beavermail_crypto::public_key(&secret));
        match (compose.encrypt_auto, compose.encrypt, self.seal_keys(compose)) {
            // Asked to encrypt but it cannot be: never sent in the clear instead.
            (false, true, Err(why)) => {
                self.error = Some(format!("Not sent: it cannot be encrypted. {why}"));
                return false;
            }
            (true, _, Ok(seal)) | (false, true, Ok(seal)) => message.seal = Some(seal),
            _ => {}
        }
        let (files, vault, id) = (compose.file_list(), self.vault.clone(), compose.id.clone());
        self.spawn(async move {
            // The copies are read now, off the window's thread, as they can be large.
            match tokio::task::spawn_blocking(move || attachments::read_files(&vault, &files)).await {
                Ok(Ok(read)) => message.attachments = read,
                Ok(Err(e)) => return Event::Sent(id, Err(MailError::Backend(e)), None),
                Err(e) => return Event::Sent(id, Err(MailError::Backend(e.to_string())), None),
            }
            let result = sender.send(message).await;
            let copy_error = match (&result, source) {
                (Ok(raw), Some(source)) if account.save_sent => source.save_sent(raw.clone()).await.err().map(|e| e.to_string()),
                _ => None,
            };
            Event::Sent(id, result.map(|_| ()), copy_error)
        });
        true
    }

    /// Puts the compose window's message in the Outbox: kept as a draft marked to send, the window closes.
    /// `send_at`: not before then ("send later"); `None` as soon as the server can be reached.
    fn queue(&mut self, compose: compose::Compose, send_at: Option<i64>) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        let draft = drafts::DraftData { queued: true, send_at, ..compose.to_draft(now) };
        let told = match send_at {
            Some(at) => format!("Scheduled for {}. BeaverMail sends it then, if it is open", compose::when_text(at)),
            None => "Saved to the Outbox: it is sent when the server can be reached".to_owned(),
        };
        match drafts::save(&self.vault, &compose.key, &draft) {
            Ok(()) => self.notice = Some((told, std::time::Instant::now())),
            Err(e) => {
                self.error = Some(format!("Could not keep the message to send later: {e}"));
                self.compose = Some(compose); // nothing is lost: the window stays
                return;
            }
        }
        self.read_drafts();
    }

    /// Sends what waits in account `serial`'s Outbox; its server just answered.
    fn send_outbox(&mut self, serial: u64) {
        let Some(key) = self.view(serial).map(|v| v.account.key()) else { return };
        // Changes made offline go first, in the order they were made.
        if let Some(source) = self.view(serial).and_then(|v| v.source.clone()) {
            let (now, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.offline_changes).into_iter().partition(|c| c.0 == serial);
            self.offline_changes = later;
            if !now.is_empty() {
                self.save_offline(); // one that fails offline again comes back through Event::Done
            }
            for (serial, index, id, action) in now {
                self.change(source.clone(), serial, index, id, action);
            }
        }
        let open = self.compose.as_ref().map(|c| c.id.clone());
        let now = chrono::Local::now().timestamp();
        for draft in drafts::load_all(&self.vault, &key).into_iter().filter(|d| d.queued && d.send_at.is_none_or(|at| at <= now)) {
            // One being edited, or already on its way, is left alone.
            if open.as_ref() == Some(&draft.id) || self.outbox_sending.contains_key(&draft.id) {
                continue;
            }
            let mut compose = compose::Compose::from_draft(serial, draft.clone());
            compose.key = key.clone();
            if self.send_message(&compose) {
                self.outbox_sending.insert(draft.id.clone(), (serial, draft));
            }
        }
    }

    /// Reads every account's drafts on this computer, sorted into drafts, Outbox and scheduled.
    fn read_drafts(&mut self) {
        self.drafts.clear();
        self.outbox.clear();
        self.scheduled.clear();
        let now = chrono::Local::now().timestamp();
        for view in &self.accounts {
            for draft in drafts::load_all(&self.vault, &view.account.key()) {
                match draft.send_at {
                    _ if !draft.queued => self.drafts.push((view.serial, draft)),
                    Some(at) if at > now => self.scheduled.push((view.serial, draft)),
                    // Its time has come: it waits like any Outbox message for the server to answer, so a
                    // send that fails offline is not tried again every frame.
                    _ => self.outbox.push((view.serial, draft)),
                }
            }
        }
    }

    /// The messages of `local`, with the account each goes from: of the drafts, those not on the server yet.
    fn kept(&self, local: Local) -> Vec<&(u64, drafts::DraftData)> {
        match local {
            Local::Drafts => self.drafts.iter().filter(|(_, d)| !d.on_server).collect(),
            Local::Outbox => self.outbox.iter().collect(),
            Local::Scheduled => self.scheduled.iter().collect(),
        }
    }

    /// Sends the scheduled messages whose time has come, and wakes the window for the next one.
    fn send_scheduled(&mut self, ctx: &egui::Context) {
        let now = chrono::Local::now().timestamp();
        let at = |d: &drafts::DraftData| d.send_at.unwrap_or(i64::MAX);
        let due: Vec<u64> = self.scheduled.iter().filter(|(_, d)| at(d) <= now).map(|(serial, _)| *serial).collect();
        if !due.is_empty() {
            // Once each: the answer counts the Outbox again.
            self.scheduled.retain(|(_, d)| at(d) > now);
            for serial in due {
                self.send_outbox(serial);
            }
        }
        if let Some(next) = self.scheduled.iter().map(|(_, d)| at(d)).min() {
            ctx.request_repaint_after(std::time::Duration::from_secs((next - now).clamp(1, 60) as u64));
        }
    }

    fn compose_window(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(mut compose) = self.compose.take() else { return };
        // Files dragged onto the window while composing.
        let dropped = compose::dropped(ctx);
        if !dropped.is_empty() {
            self.compose = Some(compose);
            self.attach_files(dropped);
            let Some(back) = self.compose.take() else { return };
            compose = back;
        }
        let senders: Vec<(u64, String, String)> = self
            .accounts
            .iter()
            .filter(|v| v.sender.is_some())
            .flat_map(|v| {
                // As recipients will see it: the name (the alias's own, else the account's) beside the address.
                let shown = |name: &str, address: &str| beavermail_core::address_text(if name.trim().is_empty() { v.account.sender_name().unwrap_or("") } else { name.trim() }, address);
                std::iter::once((v.serial, shown("", v.account.address()), String::new())).chain(v.account.aliases.iter().map(move |a| (v.serial, shown(&a.name, &a.email), a.email.clone())))
            })
            .collect();
        // The focus is dropped again the frame after the question closes, so it is asked for a few times.
        if self.refocus > 0 && let Some(field) = self.compose_focus {
            self.refocus -= 1;
            ctx.memory_mut(|m| m.request_focus(field));
            ctx.request_repaint();
        }
        if !self.confirm_discard && let Some(focused) = ctx.memory(|m| m.focused()) {
            self.compose_focus = Some(focused);
        }
        // Esc is Discard (asked first when there is text), unless it is meant for a menu or the question itself.
        let esc = !self.confirm_discard && !compose.sending && !compose.picking && compose.spell.review.is_none() && !compose.suggesting && !egui::Popup::is_any_open(ctx) && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        compose.contacts = self.contacts.clone();
        self.check_encryption(&mut compose);
        if self.settings.spelling {
            if compose.spell.language.is_empty() {
                compose.spell.language = self.spell_language();
            }
            self.want_dictionary(&compose.spell.language.clone(), false, false);
        }
        let (on, language) = (self.settings.spelling, &compose.spell.language.clone());
        let dictionaries = &self.dictionaries;
        let spelling = compose::Spelling {
            speller: dictionaries.speller(language).filter(|_| on),
            known: &self.settings.spelling_words,
            languages: if on { &dictionaries.codes } else { &[] },
            missing: (on && !dictionaries.codes.iter().any(|c| c == language) && beavermail_spell::LANGUAGES.iter().any(|l| l.code == language)).then_some(language),
            busy: dictionaries.busy.as_deref() == Some(language),
            failed: dictionaries.failed.as_ref().filter(|(c, _)| on && c == language).map(|(_, e)| e.as_str()),
            before_send: self.settings.spelling_before_send,
        };
        let outcome = if esc { compose::Outcome::Discard } else { compose::window(ctx, t, &mut compose, &senders, self.settings.rich_outgoing, &spelling, assistant::ready(&self.settings.assistant)) };
        if compose.from != compose.sig_from || compose.alias != compose.sig_alias {
            let signature = self.view(compose.from).map(|v| v.account.signature_for(&compose.alias).to_owned()).unwrap_or_default();
            compose.change_signature(compose.from, &signature);
            compose.sig_alias = compose.alias.clone();
        }
        match outcome {
            compose::Outcome::Keep => {}
            compose::Outcome::Close => {
                self.save_draft(&mut compose);
                if !compose.is_empty() && compose.snapshot() != compose.server_saved {
                    self.push_draft(&mut compose);
                }
                return;
            }
            compose::Outcome::Discard if compose.is_empty() => {
                self.delete_draft(&compose);
                return;
            }
            compose::Outcome::Discard => self.confirm_discard = true,
            compose::Outcome::Attach => {
                self.spawn(async {
                    let files = rfd::AsyncFileDialog::new().set_title("Attach files").pick_files().await;
                    Event::Picked(files.unwrap_or_default().into_iter().map(|f| f.path().to_path_buf()).collect())
                });
            }
            compose::Outcome::Send if self.settings.undo_send_secs > 0 => {
                compose.sending = true;
                compose.error = None;
                compose.send_at = Some(std::time::Instant::now() + std::time::Duration::from_secs(self.settings.undo_send_secs.into()));
            }
            compose::Outcome::Send => self.dispatch_send(&mut compose),
            compose::Outcome::Undo => {
                compose.sending = false;
                compose.send_at = None;
            }
            compose::Outcome::Schedule(at) => {
                self.queue(compose, Some(at));
                return;
            }
            compose::Outcome::Learn(word) => {
                self.settings.spelling_words.insert(word);
                self.save_settings();
            }
            compose::Outcome::Download => self.want_dictionary(&compose.spell.language.clone(), true, true),
            compose::Outcome::Assist(instruction) => {
                compose.assisting = true;
                compose.error = None;
                let draft = compose.own_text().to_owned();
                let make = move |me: &str, mails: &[llm::Mail]| llm::reply_input(&instruction, &draft, me, mails);
                self.assistant_prepare(assistant::Purpose::Reply(compose.id.clone()), Some(compose.from), compose.answers, llm::REPLY, make);
            }
        }
        if compose.send_at.is_some_and(|at| at <= std::time::Instant::now()) {
            compose.send_at = None;
            self.dispatch_send(&mut compose);
        }
        // Keep a draft of what is being written, once the text has been still for a moment.
        if !compose.sending {
            if compose.autosave_due(std::time::Duration::from_secs(2)) {
                self.save_draft(&mut compose);
            } else if compose.unsaved() {
                ctx.request_repaint_after(std::time::Duration::from_millis(600));
            }
            // A copy on the server after a longer pause: it is uploaded whole, attachments included.
            if compose.server_due(std::time::Duration::from_secs(15)) && !compose.unsaved() {
                self.push_draft(&mut compose);
            } else if !compose.is_empty() && compose.snapshot() != compose.server_saved {
                ctx.request_repaint_after(std::time::Duration::from_secs(2));
            }
        }
        if self.confirm_discard {
            let (mut discard, mut keep, mut save) = (false, false, false);
            let quitting = self.quitting;
            let modal = crate::views::modal(ctx, egui::Id::new("confirm_discard")).show(ctx, |ui| {
                ui.set_width(FORM_WIDTH * 0.8);
                ui.heading(if quitting { "Quit with this message open?" } else { "Discard this message?" });
                ui.label(RichText::new("What you wrote will be lost, unless you keep it as a draft.").color(t.text_dim));
                ui.add_space(12.0);
                ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                    let button = egui::Button::new(accelerated(if quitting { "Discard and quit" } else { "Discard" }, 0, t.on_accent)).fill(t.danger);
                    discard = ui.add(button).clicked();
                    save = ui.button(accelerated(if quitting { "Save draft and quit" } else { "Save draft" }, 0, egui::Color32::PLACEHOLDER)).clicked();
                    keep = ui.button(accelerated("Keep editing", 0, egui::Color32::PLACEHOLDER)).clicked();
                });
            });
            let letter = |k| ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, k));
            let (discard, save) = (discard || letter(egui::Key::D), save || letter(egui::Key::S));
            let keep = keep || letter(egui::Key::K);
            // Asked because the app is closing: it closes now, the window being gone.
            let close = |ctx: &egui::Context| {
                if quitting {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            };
            if discard {
                self.confirm_discard = false;
                self.delete_draft(&compose);
                close(ctx);
                return;
            }
            if save {
                self.confirm_discard = false;
                self.save_draft(&mut compose);
                // Not kept (the error says why): the app stays open with the message, rather than lose it.
                if quitting && compose.unsaved() {
                    self.quitting = false;
                    self.compose = Some(compose);
                    return;
                }
                if !compose.is_empty() && compose.snapshot() != compose.server_saved {
                    self.push_draft(&mut compose);
                }
                close(ctx);
                return;
            }
            if keep || modal.should_close() {
                self.confirm_discard = false;
                self.quitting = false;
                self.refocus = 3;
            }
        }
        self.compose = Some(compose);
    }

    /// Closing waits for the changes in flight; Quit now keeps them for the next run instead.
    fn closing_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        if !self.closing {
            return;
        }
        let n = self.in_flight.len() + self.tasks_sending();
        let mut quit = n == 0;
        if n > 0 {
            crate::views::modal(ctx, egui::Id::new("closing")).show(ctx, |ui| {
                ui.set_width(FORM_WIDTH * 0.8);
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(16.0));
                    ui.heading("Finishing changes on the server");
                });
                let text = format!("BeaverMail closes once the server confirms {n} change{}.", if n == 1 { "" } else { "s" });
                ui.label(RichText::new(text).color(t.text_dim));
                ui.add_space(12.0);
                ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                    quit = ui.button(accelerated("Quit now", 0, egui::Color32::PLACEHOLDER)).on_hover_text("The changes are made at the next start").clicked();
                });
            });
            quit |= ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Q));
        }
        if quit {
            // Tasks changed here stay in the archive as they are, and go at the next start.
            if !self.in_flight.is_empty() {
                self.offline_changes.append(&mut self.in_flight);
                self.save_offline();
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// The stored mail is protected by a passphrase that has not been entered, and the prompt is showing.
    fn locked(&self) -> bool {
        self.vault.is_locked() && !self.unlock_skipped
    }

    /// What the user did to an attachment chip.
    /// The text of open message `id` of the reader: the one the tab is for, or another of its conversation.
    fn body_of(&self, id: MessageId) -> Option<&OpenBody> {
        if self.message == Some(id) {
            return self.body.as_ref();
        }
        self.unfolded.iter().find(|u| u.id == id).and_then(|u| u.body.as_ref()?.as_ref().ok())
    }

    fn use_attachment(&mut self, id: MessageId, index: u32, what: views::ChipAction) {
        let name = self.body_of(id).and_then(|b| b.data.files().find(|a| a.index == index)).map(|a| a.name.clone());
        match what {
            views::ChipAction::Toggle => {
                if !self.attach_selected.remove(&(id.0, index)) {
                    self.attach_selected.insert((id.0, index));
                }
            }
            views::ChipAction::SaveAs => self.save_attachments(id, vec![index]),
            views::ChipAction::Open => {
                if let Some(name) = name.filter(|n| attachments::is_risky(n)) {
                    self.confirm_open = Some((id, index, name));
                } else {
                    self.fetch_attachment(id, index);
                }
            }
        }
    }

    fn fetch_attachment(&mut self, id: MessageId, index: u32) {
        let Some(source) = self.serial_of(id).and_then(|s| self.view(s)?.source.clone()) else { return };
        self.spawn(async move { Event::Attachment(source.attachment(id, index).await) });
    }

    /// Asks where to save, then saves: one attachment into a file of the user's choosing, several into
    /// a folder (names that exist get a number, nothing is overwritten).
    fn save_attachments(&mut self, id: MessageId, indexes: Vec<u32>) {
        let Some(source) = self.serial_of(id).and_then(|s| self.view(s)?.source.clone()) else { return };
        let listed = |i: u32| self.body_of(id).and_then(|b| b.data.files().find(|a| a.index == i)).or_else(|| self.library.file((id, i)).map(|f| &f.file));
        let names: Vec<(u32, String)> = indexes.iter().filter_map(|i| listed(*i)).map(|a| (a.index, attachments::safe_name(&a.name))).collect();
        let Some(first) = names.first().map(|(_, n)| n.clone()) else { return };
        self.spawn(async move {
            let one = names.len() == 1;
            let dialog = rfd::AsyncFileDialog::new();
            let target = if one { dialog.set_title("Save attachment").set_file_name(&first).save_file().await } else { dialog.set_title("Save attachments to…").pick_folder().await };
            let Some(target) = target else { return Event::Saved(Ok(None)) };
            let target = target.path().to_path_buf();
            let mut saved = Vec::new();
            for (index, name) in &names {
                let (_, bytes) = match source.attachment(id, *index).await {
                    Ok(file) => file,
                    Err(e) => return Event::Saved(Err(format!("Could not get {name}: {e}"))),
                };
                let path = if one { target.clone() } else { attachments::unique(&target, name) };
                if let Err(e) = std::fs::write(&path, &bytes) {
                    return Event::Saved(Err(format!("{}: {e}", path.display())));
                }
                saved.push(path);
            }
            Event::Saved(Ok(Some(if one { format!("Saved to {}", saved[0].display()) } else { format!("Saved {} files to {}", saved.len(), target.display()) })))
        });
    }

    fn open_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some((id, index, name)) = self.confirm_open.clone() else { return };
        let (mut open, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("confirm_open")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.85);
            ui.heading("Open this file?");
            ui.label(RichText::new(format!("{} can run programs or change your computer when opened. Only open it if you were expecting it from someone you trust.", attachments::safe_name(&name))).color(t.text_dim));
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                open = ui.add(egui::Button::new(RichText::new("Open anyway").color(t.on_accent)).fill(t.danger)).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if open {
            self.fetch_attachment(id, index);
        }
        if open || cancel || modal.should_close() {
            self.confirm_open = None;
        }
    }

    /// The language new messages are checked in: the one chosen, or the system's.
    fn spell_language(&self) -> String {
        match self.settings.spelling_language.as_str() {
            "" => self.dictionaries.default_code(),
            code => code.to_owned(),
        }
    }

    /// Reads dictionary `code` on a worker, or downloads it when `download`, unless it is loaded or on its
    /// way; one that failed is tried again only with `retry`.
    fn want_dictionary(&mut self, code: &str, download: bool, retry: bool) {
        if let Some(job) = self.dictionaries.want(code, download, retry) {
            let code = code.to_owned();
            self.spawn(async move {
                let result = tokio::task::spawn_blocking(job).await.unwrap_or_else(|e| Err(e.to_string()));
                Event::Dictionary(code, result.map(Arc::new))
            });
        }
    }

    fn save_settings(&mut self) {
        if let Err(e) = store::save_settings(&self.settings) {
            self.error = Some(e);
        }
    }

    /// Starts a change to how stored mail is protected, on a worker thread.
    fn run_vault(&mut self, request: security::Request, ctx: &egui::Context) {
        let (vault, archive, tx, ctx) = (self.vault.clone(), self.archive.clone(), self.tx.clone(), ctx.clone());
        match request {
            security::Request::Skip => self.unlock_skipped = true,
            security::Request::Apply(mode, passphrase) => {
                let job = Arc::new(security::Job::default());
                self.vault_job = Some(job.clone());
                self.runtime.spawn_blocking(move || {
                    let progress = |done: usize, total: usize| {
                        job.done.store(done, std::sync::atomic::Ordering::Relaxed);
                        job.total.store(total, std::sync::atomic::Ordering::Relaxed);
                        ctx.request_repaint();
                    };
                    let result = vault.set_mode(mode, passphrase.as_deref(), &progress).and_then(|()| archive.rekey(vault.derived_key("index").as_deref()));
                    let _ = tx.send(Event::Vault(VaultOutcome::Applied(mode, result)));
                    ctx.request_repaint();
                });
            }
            security::Request::Unlock(passphrase) => {
                self.unlocking = true;
                self.runtime.spawn_blocking(move || {
                    let _ = tx.send(Event::Vault(VaultOutcome::Unlocked(vault.unlock(&passphrase).and_then(|()| archive.unlock(vault.derived_key("index").as_deref())))));
                    ctx.request_repaint();
                });
            }
            security::Request::Recover(code) => {
                self.unlocking = true;
                self.runtime.spawn_blocking(move || {
                    let _ = tx.send(Event::Vault(VaultOutcome::Recovered(vault.recover(&code).and_then(|()| archive.unlock(vault.derived_key("index").as_deref())))));
                    ctx.request_repaint();
                });
            }
            security::Request::CreateRecovery => match self.vault.add_recovery() {
                Ok(code) => self.security.show_code(code),
                Err(e) => self.error = Some(format!("Could not make a recovery key: {e}")),
            },
            security::Request::RemoveRecovery => match self.vault.remove_recovery() {
                Ok(()) => self.notice = Some(("Recovery key removed".into(), std::time::Instant::now())),
                Err(e) => self.error = Some(format!("Could not remove the recovery key: {e}")),
            },
            security::Request::Reset => {
                self.unlocking = true;
                self.runtime.spawn_blocking(move || {
                    let _ = tx.send(Event::Vault(VaultOutcome::Reset(vault.reset().and_then(|()| archive.reset(vault.derived_key("index").as_deref())))));
                    ctx.request_repaint();
                });
            }
        }
    }

    /// Saves a recovery key just made to a text file the user picks.
    fn save_recovery(&mut self, code: String) {
        self.spawn(async move {
            let Some(file) = rfd::AsyncFileDialog::new().set_title("Save recovery key").set_file_name("BeaverMail recovery key.txt").save_file().await else { return Event::Saved(Ok(None)) };
            let text = format!("BeaverMail recovery key\n\n{code}\n\nIt opens the mail stored by BeaverMail on your computer if its key or your passphrase is lost.\n");
            Event::Saved(std::fs::write(file.path(), text).map(|()| Some(format!("Saved to {}", file.path().display()))).map_err(|e| format!("{}: {e}", file.path().display())))
        });
    }

    fn apply_vault(&mut self, outcome: VaultOutcome) {
        self.unlocking = false;
        match outcome {
            VaultOutcome::Applied(mode, result) => {
                self.vault_job = None;
                self.security.clear_passphrases();
                self.security.mode = None;
                match result {
                    Ok(()) => {
                        let text = match mode {
                            Mode::Off => "Stored mail is no longer encrypted",
                            Mode::System => "Stored mail is encrypted with a key kept by this computer",
                            Mode::Passphrase => "Stored mail is encrypted with your passphrase",
                        };
                        self.notice = Some((text.into(), std::time::Instant::now()));
                    }
                    Err(e) => self.error = Some(e.to_string()),
                }
            }
            VaultOutcome::Unlocked(Ok(())) => {
                self.security.clear_unlock();
                self.load_offline();
                self.refresh_folders(LOCAL_SERIAL);
            }
            VaultOutcome::Unlocked(Err(MailError::Auth(_))) => self.security.unlock_error = Some("That passphrase does not open the stored mail.".into()),
            VaultOutcome::Unlocked(Err(e)) => self.security.unlock_error = Some(e.to_string()),
            VaultOutcome::Recovered(Ok(())) => {
                self.load_offline();
                self.refresh_folders(LOCAL_SERIAL);
                self.security.clear_unlock();
                self.security.mode = None;
                self.notice = Some(("Stored mail is open again, unlocked by this computer from now on".into(), std::time::Instant::now()));
            }
            VaultOutcome::Recovered(Err(MailError::Auth(_))) => self.security.unlock_error = Some("That recovery key does not open the stored mail. Check it and try again.".into()),
            VaultOutcome::Recovered(Err(e)) => self.security.unlock_error = Some(e.to_string()),
            VaultOutcome::Reset(Ok(())) => {
                self.security.clear_unlock();
                self.security.mode = None;
                self.notice = Some(("Stored mail was deleted and will be downloaded again".into(), std::time::Instant::now()));
            }
            VaultOutcome::Reset(Err(e)) => self.error = Some(e.to_string()),
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        if !self.show_settings {
            return;
        }
        // The page of keys reads them here: the vault is not read while the window draws.
        let key_ids: Vec<encryption::Keys> = if self.settings_page == SettingsPage::Encryption {
            let addresses: Vec<String> = self.accounts.iter().map(|v| v.account.address().to_lowercase()).collect();
            addresses
                .into_iter()
                .map(|a| encryption::Keys { openpgp: self.own_key(&a).and_then(|k| beavermail_crypto::short_id(&k)), smime: self.own_certificate(&a).and_then(|c| beavermail_crypto::certificate_info(&c)), address: a })
                .collect()
        } else {
            Vec::new()
        };
        let mut key_action = None;
        // Spelling: a language chosen (read or downloaded then), a downloaded dictionary to remove.
        let (spell_now, mut spell_pick, mut spell_remove) = (self.spell_language(), None::<String>, None::<String>);
        let mut calendar_page = None;
        // An account page edits a copy of the account; the page of a removed account falls back to the first page.
        if let SettingsPage::Account(serial) = self.settings_page {
            match self.view(serial) {
                Some(view) if self.account_edit.as_ref().is_none_or(|f| f.editing != Some(serial)) => {
                    self.account_edit = Some(NewAccount::editing(serial, &view.account));
                }
                Some(_) => {}
                None => self.leave_settings_page(Some(SettingsPage::Accounts)),
            }
        }
        let account = match self.settings_page {
            SettingsPage::Account(serial) => self.view(serial).map(|v| v.account.clone()),
            _ => None,
        };
        let dirty = account.as_ref().zip(self.account_edit.as_ref()).is_some_and(|(a, form)| form.changed(a));
        let mut changed = false;
        let mut filter_action = None;
        let mut assistant_page = None;
        let mut rescreen = false;
        let mut vault_request = None;
        let mut unlock_again = false;
        // Where the user asked to go: another page, or `None` to close Settings.
        let mut goto: Option<Option<SettingsPage>> = None;
        let (mut save, mut discard, mut add) = (false, false, false);
        let mut page_action = None;
        let (mode, locked, job) = (self.vault.mode(), self.vault.is_locked(), self.vault_job.clone());
        // Opens centred at a height that fits; moved and resized by the user from there, and remembered.
        let height = (ctx.content_rect().height() - 120.0).clamp(380.0, 640.0);
        let frame = egui::Frame::window(&ctx.global_style()).inner_margin(0);
        let mut close = false;
        egui::Window::new("Settings")
            .id(egui::Id::new("settings"))
            .frame(frame)
            .title_bar(false)
            .collapsible(false)
            .resizable(true)
            .constrain(true)
            // No smaller than it opens: it only grows.
            .min_size(vec2(SETTINGS_WIDTH, height))
            .default_size(vec2(SETTINGS_WIDTH, height))
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .show(ctx, |ui| {
            // The same height on every page, so the window does not jump when the page changes.
            let (width, height) = (ui.available_width().max(SETTINGS_WIDTH), ui.available_height().max(height));
            ui.set_width(width);
            ui.set_height(height);
            let corner = egui::Rect::from_min_size(ui.max_rect().right_top() + vec2(-12.0 - theme::CONTROL_H, 12.0), vec2(theme::CONTROL_H, theme::CONTROL_H));
            // Painted once the sidebar's width is known, behind it and down to the window's bottom edge.
            let nav_fill = ui.painter().add(egui::Shape::Noop);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                let nav = egui::Frame::new().inner_margin(12);
                let nav = nav.show(ui, |ui| ui.vertical(|ui| {
                    ui.set_width(SETTINGS_NAV - 24.0);
                    ui.set_height(height - 24.0);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let label = |ui: &mut egui::Ui, text: RichText| {
                        ui.horizontal(|ui| {
                            ui.add_space(12.0);
                            ui.label(text);
                        });
                    };
                    ui.add_space(6.0);
                    label(ui, RichText::new("Settings").heading());
                    ui.add_space(14.0);
                    for page in SettingsPage::ALL {
                        // An account's page sits under Accounts.
                        let selected = self.settings_page == page || (page == SettingsPage::Accounts && matches!(self.settings_page, SettingsPage::Account(_)));
                        if views::settings_row(ui, t, page.title(), page.icon(), selected).clicked() && self.settings_page != page {
                            goto = Some(Some(page));
                        }
                    }
                }));
                let side = egui::Rect::from_min_size(nav.response.rect.min, vec2(nav.response.rect.width(), height));
                ui.painter().set(nav_fill, egui::epaint::RectShape::filled(side, egui::CornerRadius { nw: 14, sw: 14, ne: 0, se: 0 }, t.bg));
                ui.painter().vline(side.right(), side.y_range(), egui::Stroke::new(1.0, t.border));
                egui::Frame::new().inner_margin(egui::Margin { left: 28, right: 24, top: 26, bottom: 20 }).show(ui, |ui| ui.vertical(|ui| {
                    ui.set_width(width - SETTINGS_NAV - 52.0);
                    ui.set_height(height - 46.0);
                    ui.spacing_mut().item_spacing.x = 8.0;
                    // The title wraps short of the close button in the corner.
                    ui.scope(|ui| { ui.set_max_width(ui.available_width() - theme::CONTROL_H); match &account {
                        Some(account) => {
                            if ui.add(egui::Button::image_and_text(Icon::ChevronLeft.image(icons::SIZE, t.text_dim), RichText::new("Accounts").color(t.text_dim)).frame(false)).on_hover_text("Back to the list of accounts").clicked() {
                                goto = Some(Some(SettingsPage::Accounts));
                            }
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                let (rect, _) = ui.allocate_exact_size(vec2(views::AVATAR, views::AVATAR), egui::Sense::hover());
                                views::avatar(ui, t, account.address(), rect.center(), views::AVATAR);
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.label(RichText::new(account.address()).heading());
                                    let sent_as = account.sender_name().map_or("Sent with the address alone".to_owned(), |name| format!("Sent as {name}"));
                                    ui.label(RichText::new(sent_as).color(t.text_dim));
                                });
                            });
                        }
                        None => {
                            ui.label(RichText::new(self.settings_page.title()).heading());
                            ui.label(RichText::new(self.settings_page.about()).color(t.text_dim));
                        }
                    } });
                    ui.add_space(14.0);
                    // What is left once the footer, its gap and the spacing around both are taken off.
                    let body = (ui.available_height() - theme::CONTROL_H - 8.0 - 2.0 * ui.spacing().item_spacing.y).max(0.0);
                    egui::ScrollArea::vertical().id_salt(("settings_page", self.settings_page)).max_height(body).min_scrolled_height(body).auto_shrink([false, false]).show(ui, |ui| {
                        // Room between the page and its scroll bar.
                        ui.set_max_width(ui.available_width() - 16.0);
                        let hint = |ui: &mut egui::Ui, text: &str| ui.label(RichText::new(text).size(13.0).color(t.text_dim));
                        match self.settings_page {
                            SettingsPage::Accounts => {
                                if self.accounts.is_empty() {
                                    add = views::empty_state(ui, t, "No accounts yet", "Add one to start reading your mail.", Some("Add account"));
                                } else {
                                    for view in &self.accounts {
                                        if views::settings_row(ui, t, view.account.address(), None, false).clicked() {
                                            goto = Some(Some(SettingsPage::Account(view.serial)));
                                        }
                                    }
                                    ui.add_space(12.0);
                                    add = ui.add(egui::Button::image_and_text(Icon::Plus.image(icons::SIZE, t.text_dim), "Add account")).clicked();
                                }
                            }
                            SettingsPage::Account(_) => {
                                if let Some(form) = &mut self.account_edit {
                                    let folders: Vec<(String, String)> = form.editing.and_then(|serial| self.accounts.iter().find(|v| v.serial == serial)).map(|v| {
                                        v.mailboxes.iter().filter(|m| matches!(m.role, Role::Archive | Role::Other)).map(|m| (m.name.clone(), views::folder_path(&m.name, m.role, m.delimiter))).collect()
                                    }).unwrap_or_default();
                                    let view = form.editing.and_then(|serial| self.accounts.iter().find(|v| v.serial == serial));
                                    let quota = view.and_then(|v| v.quota);
                                    page_action = account_page(ui, t, form, &folders, quota);
                                }
                            }
                            SettingsPage::Reading => {
                                let modes = [
                                    (DisplayMode::Plain, "Plain text", "The safest view. Links stay clickable; images and styling are dropped."),
                                    (DisplayMode::Simplified, "Simplified HTML", "Keeps headings, lists, quotes and links. Never loads images, fonts or trackers."),
                                    (DisplayMode::Original, "Original HTML", "Layout and colours as the sender designed them. Nothing is loaded from a server, so no tracking."),
                                ];
                                changed |= views::choice(ui, t, "Show messages as", &mut self.settings.display, &modes);
                                ui.add_space(12.0);
                                let about = "One row per conversation, with your replies from Sent. Archive, Delete and Mark as read act on all of it.";
                                changed |= views::switch_row(ui, t, &mut self.settings.threads, "Group messages into conversations", about).changed();
                                ui.add_space(4.0);
                                // (reading pane, below the list)
                                let mut place = (self.settings.reading_pane, self.settings.reading_pane && self.settings.reader_below);
                                let places = [
                                    ((true, false), "Beside the list", "A click shows the message on the right of the list."),
                                    ((true, true), "Below the list", "A click shows the message under the list, which keeps the whole width."),
                                    ((false, false), "Only in a tab", "The list takes the whole window. A click selects a message; Enter or a double click opens it in a tab."),
                                ];
                                if views::choice(ui, t, "Show the message", &mut place, &places) {
                                    (self.settings.reading_pane, self.settings.reader_below) = place;
                                    changed = true;
                                }
                                ui.add_space(8.0);
                                section_title(ui, "Links");
                                hint(ui, "A link opens straight where it leads, without the redirects of Google, Outlook, Facebook and others, and without known tracking parameters (utm_…, fbclid, gclid and more). Right-click a link to copy it clean.");
                                ui.add_space(4.0);
                                ui.label("Also remove these parameters");
                                changed |= ui.add(field(&mut self.settings.link_params).hint_text("ref, src, trk_*")).changed();
                                hint(ui, "Separated by commas or spaces; a name ending in * removes every parameter that starts so.");
                                ui.add_space(12.0);
            if !self.settings.remote_senders.is_empty() {
                ui.label(RichText::new("Senders that may load remote content").family(theme::bold()));
                let mut forget = None;
                for address in &self.settings.remote_senders {
                    ui.horizontal(|ui| {
                        ui.label(address);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("Remove").clicked() {
                                forget = Some(address.clone());
                            }
                        });
                    });
                }
                if let Some(address) = forget {
                    self.settings.set_remote(&address, false);
                    changed = true;
                }
            }
            if !self.settings.sender_display.is_empty() {
                ui.label(RichText::new("Senders with their own setting").family(theme::bold()));
                let mut forget = None;
                for (address, mode) in &self.settings.sender_display {
                    ui.horizontal(|ui| {
                        let label = match mode { DisplayMode::Original => "Original HTML", DisplayMode::Simplified => "Simplified HTML", DisplayMode::Plain => "Plain text" };
                        ui.label(format!("{address}  ·  {label}"));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("Remove").clicked() {
                                forget = Some(address.clone());
                            }
                        });
                    });
                }
                if let Some(address) = forget {
                    self.settings.sender_display.remove(&address);
                    changed = true;
                }
            }
                            }
                            SettingsPage::Appearance => {
                                let about = "How close together the folders, address books and calendars sit in the sidebar, and the rows of the message table.";
                                let densities = [(Density::Compact, "Compact", about), (Density::Normal, "Normal", about), (Density::Comfortable, "Comfortable", about)];
                                changed |= views::choice(ui, t, "Density", &mut self.settings.density, &densities);
                                ui.add_space(12.0);
                                let layouts = [
                                    (ListLayout::Cards, "Cards", "The sender, the subject and a line of the text of each message."),
                                    (ListLayout::Table, "Table", "One line per message, in columns: click a title to order by it, drag the edge between two to make them wider."),
                                ];
                                changed |= views::choice(ui, t, "Message list", &mut self.settings.list_layout, &layouts);
                            }
                            SettingsPage::Calendars => {
                                self.ensure_local_calendar();
                                changed |= calendars::reminder_defaults(ui, t, &mut self.settings.reminder_timed, &mut self.settings.reminder_all_day);
                                let (edited, action) = calendars::page(ui, t, &mut self.settings.calendars, &mut self.calendar_logins);
                                if edited {
                                    changed = true;
                                    self.calendar_version += 1;
                                }
                                calendar_page = action;
                            }
                            SettingsPage::Writing => {
                                let about = "Bold, lists, links and quotes. The plain-text part is always sent, readable as written. Off: plain text only.";
                                changed |= views::switch_row(ui, t, &mut self.settings.rich_outgoing, "Write in Markdown and send an HTML version too", about).changed();
                                ui.add_space(12.0);
                                ui.label("Undo send");
                                let secs = &mut self.settings.undo_send_secs;
                                egui::ComboBox::from_id_salt("undo_send").selected_text(if *secs == 0 { "Off".to_owned() } else { format!("{secs} seconds") }).show_ui(ui, |ui| {
                                    for n in [0, 5, 10, 20, 30] {
                                        changed |= ui.selectable_value(secs, n, if n == 0 { "Off".to_owned() } else { format!("{n} seconds") }).changed();
                                    }
                                });
                                hint(ui, "After Send the message waits here, so you can take it back. Off sends it at once.");
                                ui.add_space(12.0);
                                section_title(ui, "Spelling");
                                let about = "Words spelled wrong get a wavy red line; right-click one for its spellings.";
                                changed |= views::switch_row(ui, t, &mut self.settings.spelling, "Check spelling as you write", about).changed();
                                if self.settings.spelling {
                                    let dictionaries = &self.dictionaries;
                                    ui.add_space(8.0);
                                    ui.label("Language");
                                    ui.horizontal(|ui| {
                                        egui::ComboBox::from_id_salt("spelling_language").width(240.0).selected_text(beavermail_spell::name(&spell_now)).show_ui(ui, |ui| {
                                            for code in &dictionaries.codes {
                                                if ui.selectable_label(*code == spell_now, beavermail_spell::name(code)).clicked() {
                                                    spell_pick = Some(code.clone());
                                                }
                                            }
                                            if dictionaries.codes.is_empty() {
                                                ui.label(RichText::new("No dictionaries on this computer yet").color(t.text_dim));
                                            }
                                        });
                                        let look = egui::containers::menu::MenuConfig::new().style(views::menu_look);
                                        egui::containers::menu::MenuButton::new("Add a language…").config(look).ui(ui, |ui| {
                                            // What is typed stays while the menu is reopened, until a language is picked.
                                            let id = ui.id().with("search");
                                            let mut query: String = ui.data_mut(|d| d.get_temp(id)).unwrap_or_default();
                                            // The box centres itself in all the height it is given: a menu would give it the screen's.
                                            let search = ui.allocate_ui_with_layout(vec2(240.0, theme::CONTROL_H), Layout::left_to_right(Align::Center), |ui| views::search_box(ui, t, &mut query, "Search languages", 240.0, true)).inner;
                                            let needle = query.trim().to_lowercase();
                                            let found: Vec<_> = beavermail_spell::LANGUAGES
                                                .iter()
                                                .filter(|l| !dictionaries.codes.iter().any(|c| c == l.code))
                                                .filter(|l| l.name.to_lowercase().contains(&needle) || l.code.to_lowercase().contains(&needle))
                                                .collect();
                                            let enter = search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                            egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                                                for (i, language) in found.iter().enumerate() {
                                                    if ui.button(language.name).clicked() || (enter && i == 0) {
                                                        spell_pick = Some(language.code.to_owned());
                                                        ui.close();
                                                    }
                                                }
                                                if found.is_empty() {
                                                    ui.label(RichText::new("No language matches").color(t.text_dim));
                                                }
                                            });
                                            if spell_pick.is_some() {
                                                query.clear();
                                            }
                                            ui.data_mut(|d| d.insert_temp(id, query));
                                        }).0.on_hover_text("Download a dictionary from LibreOffice's collection, 1 to 10 MB");
                                        if let Some(code) = &dictionaries.busy {
                                            ui.spinner();
                                            let doing = if dictionaries.codes.contains(code) { "Loading" } else { "Downloading" };
                                            ui.label(RichText::new(format!("{doing} {}…", beavermail_spell::name(code))).color(t.text_dim));
                                        } else if !dictionaries.codes.contains(&spell_now) && beavermail_spell::LANGUAGES.iter().any(|l| l.code == spell_now) && ui.button("Download").clicked() {
                                            spell_pick = Some(spell_now.clone());
                                        }
                                    });
                                    if let Some((code, error)) = &dictionaries.failed {
                                        ui.horizontal(|ui| {
                                            ui.add(egui::Label::new(RichText::new(format!("Could not get {}: {error}", beavermail_spell::name(code))).size(13.0).color(t.danger)).wrap());
                                            if ui.button("Try again").clicked() {
                                                spell_pick = Some(code.clone());
                                            }
                                        });
                                    }
                                    hint(ui, "New messages are checked in this language; a message can be switched under its text. Dictionaries are the system's, or downloaded from LibreOffice's collection (1 to 10 MB each).");
                                    ui.add_space(8.0);
                                    let about = "Send first goes through the words marked, one by one; off, they are checked only with Check spelling (F7).";
                                    changed |= views::switch_row(ui, t, &mut self.settings.spelling_before_send, "Check spelling before sending", about).changed();
                                    let downloaded: Vec<&String> = dictionaries.codes.iter().filter(|c| dictionaries.downloaded(c)).collect();
                                    if !downloaded.is_empty() {
                                        ui.add_space(8.0);
                                        ui.label(RichText::new("Downloaded dictionaries").family(theme::bold()));
                                        for code in downloaded {
                                            ui.horizontal(|ui| {
                                                ui.label(beavermail_spell::name(code));
                                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                    if ui.button("Remove").clicked() {
                                                        spell_remove = Some(code.clone());
                                                    }
                                                });
                                            });
                                        }
                                    }
                                    ui.add_space(8.0);
                                    ui.label(RichText::new("Your words").family(theme::bold()));
                                    if self.settings.spelling_words.is_empty() {
                                        hint(ui, "None yet. Right-click a word marked wrong and choose Add to dictionary.");
                                    }
                                    let mut forget = None;
                                    for word in &self.settings.spelling_words {
                                        ui.horizontal(|ui| {
                                            ui.label(word);
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                if ui.button("Remove").clicked() {
                                                    forget = Some(word.clone());
                                                }
                                            });
                                        });
                                    }
                                    if let Some(word) = forget {
                                        self.settings.spelling_words.remove(&word);
                                        changed = true;
                                    }
                                }
                            }
                            SettingsPage::Labels => {
                                changed |= labels::page(ui, t, &mut self.settings.labels);
                            }
                            SettingsPage::Filters => {
                                let accounts: Vec<(String, String)> = self.accounts.iter().map(|v| (v.account.key(), v.account.address().to_owned())).collect();
                                if !accounts.iter().any(|(k, _)| *k == self.filter_account) {
                                    self.filter_account = accounts.first().map(|(k, _)| k.clone()).unwrap_or_default();
                                }
                                let view = self.accounts.iter().find(|v| v.account.key() == self.filter_account);
                                let title = |name: &str| view.and_then(|v| v.mailboxes.iter().find(|m| m.name == name)).map_or_else(|| name.to_owned(), |m| views::folder_path(&m.name, m.role, m.delimiter));
                                let busy = view.is_some_and(|v| self.filtering.contains(&v.serial));
                                filter_action = filters::page(ui, t, &accounts, &self.filter_account, &self.settings.filters, &title, busy.then_some(self.running_filter).flatten(), busy);
                            }
                            SettingsPage::Spam => {
                                let about = "Mail from a new sender that fails a check waits under Suspicious, beside the Inbox.";
                                if views::switch_row(ui, t, &mut self.settings.hold_suspicious, "Hold suspicious mail from new senders apart from the Inbox", about).changed() {
                                    changed = true;
                                    rescreen = true;
                                }
                                section_title(ui, "Trusted senders");
                                hint(ui, "Their mail always reaches the Inbox, unless your server says it is forged.");
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    let field = ui.add(sized_field(&mut self.trust_input, FIELD_WIDTH).hint_text("name@example.com or @example.com"));
                                    let key = trusted_key(&self.trust_input);
                                    let add = ui.add_enabled(key.is_some(), egui::Button::new("Add")).on_disabled_hover_text("An address, or @ and a domain");
                                    let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                    if let Some(key) = key.filter(|_| add.clicked() || enter) {
                                        self.settings.set_mark(&key, Some(true));
                                        self.trust_input.clear();
                                        (changed, rescreen) = (true, true);
                                    }
                                });
                                // Spam marks only grow, so they are found by a search, never listed whole.
                                let marked_spam = self.settings.marked.values().filter(|v| !**v).count();
                                let query = self.spam_query.trim().to_lowercase();
                                let found: Vec<String> = self.settings.marked.iter().filter(|(k, v)| !**v && !query.is_empty() && k.contains(&query)).map(|(k, _)| k.clone()).collect();
                                const SHOWN: usize = 10;
                                for (title, trusted, empty) in [
                                    ("", true, "None yet. Choose Trust on a message from a new sender, or add one here."),
                                    ("Marked as spam", false, "None. Spam or Block sender on a message puts its sender here."),
                                ] {
                                    if !title.is_empty() {
                                        section_title(ui, title);
                                    }
                                    let keys: Vec<String> = if trusted { self.settings.marked.iter().filter(|(_, v)| **v).map(|(k, _)| k.clone()).collect() } else { found.iter().take(SHOWN).cloned().collect() };
                                    if trusted && keys.is_empty() || !trusted && marked_spam == 0 {
                                        hint(ui, empty);
                                    } else if !trusted {
                                        hint(ui, &format!("{} marked, senders and domains. Search for one to take its mark off.", views::thousands(marked_spam as u32)));
                                        ui.add_space(4.0);
                                        ui.add(sized_field(&mut self.spam_query, FIELD_WIDTH).hint_text("Search an address or domain"));
                                        if !query.is_empty() && found.is_empty() {
                                            hint(ui, "No marked sender matches.");
                                        } else if found.len() > SHOWN {
                                            hint(ui, &format!("{} more match: type more of the address.", found.len() - SHOWN));
                                        }
                                    }
                                    for key in keys {
                                        ui.horizontal(|ui| {
                                            let shown = match key.strip_prefix('@') {
                                                Some(domain) => format!("Everyone at {domain}"),
                                                None => key.clone(),
                                            };
                                            ui.label(shown);
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                if ui.button("Remove").clicked() {
                                                    self.settings.set_mark(&key, None);
                                                    (changed, rescreen) = (true, true);
                                                }
                                            });
                                        });
                                    }
                                }
                                ui.add_space(16.0);
                                let any = !self.settings.marked.is_empty();
                                if any && !self.confirm_forget_marks {
                                    hint(ui, "Mail in your Spam folder keeps counting as spam whatever is listed here.");
                                    if ui.button("Forget every mark and example…").clicked() {
                                        self.confirm_forget_marks = true;
                                    }
                                } else if any {
                                    ui.label("Forget every sender and message you marked?");
                                    hint(ui, "The filter goes back to its own checks and the Spam folder. Nothing moves on the server.");
                                    ui.horizontal(|ui| {
                                        if ui.add(egui::Button::new(RichText::new("Forget").color(t.on_accent)).fill(t.danger)).clicked() {
                                            self.settings.marked.clear();
                                            self.known.forget();
                                            match self.archive.clear_examples() {
                                                Ok(()) => (changed, rescreen) = (true, true),
                                                Err(e) => self.error = Some(e.to_string()),
                                            }
                                            self.confirm_forget_marks = false;
                                        }
                                        if ui.button("Cancel").clicked() {
                                            self.confirm_forget_marks = false;
                                        }
                                    });
                                }
                            }
                            SettingsPage::Encryption => {
                                key_action = encryption::page(ui, t, &key_ids);
                            }
                            SettingsPage::Storage => {
                                vault_request = security::section(ui, t, &mut self.security, mode, locked, self.vault.has_recovery(), job.as_deref());
                                if locked && ui.button("Unlock…").clicked() {
                                    unlock_again = true;
                                }
                                section_title(ui, "Data folder");
                                if let Ok(dir) = store::data_dir() {
                                    hint(ui, &format!("Messages, the search index and keys are kept in {}", dir.display()));
                                    ui.add_space(4.0);
                                    ui.horizontal(|ui| {
                                        if ui.add_enabled(!self.data_checking && job.is_none(), egui::Button::new("Change…")).on_disabled_hover_text("Wait for the current change to end").clicked() {
                                            self.data_checking = true;
                                            self.data_move = None;
                                            self.spawn(async move {
                                                let Some(to) = rfd::AsyncFileDialog::new().set_title("Move the data folder to").set_directory(&dir).pick_folder().await else { return Event::DataFolder(None) };
                                                let to = to.path().to_owned();
                                                Event::DataFolder(tokio::task::spawn_blocking(move || relocate::check(&dir, &to)).await.ok())
                                            });
                                        }
                                        if self.data_checking {
                                            ui.spinner();
                                        }
                                    });
                                    if let Some(Err(e)) = &self.data_move {
                                        ui.label(RichText::new(e).size(13.0).color(t.danger));
                                    }
                                }
                            }
                            SettingsPage::Assistant => {
                                let (edited, action) = assistant::page(ui, t, &mut self.settings.assistant, &mut self.assistant);
                                changed |= edited;
                                assistant_page = action;
                            }
                            SettingsPage::Troubleshooting => {
                                let about = "How long messages take to open, and what fails. Never the text, subject or addresses of a message.";
                                if views::switch_row(ui, t, &mut self.settings.diagnostics, "Write a diagnostic log", about).changed() {
                                    diag::set(store::data_dir().ok().filter(|_| self.settings.diagnostics).as_deref());
                                    changed = true;
                                }
                                if let Ok(dir) = store::data_dir() {
                                    ui.add_space(8.0);
                                    hint(ui, &format!("Kept in {}", diag::path(&dir).display()));
                                    let found = diag::path(&dir).exists();
                                    if ui.add_enabled(found, egui::Button::new("Show the log")).on_disabled_hover_text("Nothing written yet").clicked()
                                        && let Err(e) = opener::open(&dir)
                                    {
                                        self.error = Some(format!("Could not open {}: {e}", dir.display()));
                                    }
                                }
                            }
                        }
                    });
                    ui.add_space(8.0);
                    ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                        if !dirty {
                            if ui.button("Done").clicked() {
                                goto = Some(None);
                            }
                            return;
                        }
                        let ready = self.account_edit.as_ref().is_some_and(NewAccount::ready);
                        let button = egui::Button::new(RichText::new("Save changes").color(t.on_accent)).fill(t.accent);
                        save = ui.add_enabled(ready, button).on_disabled_hover_text("User and IMAP server are required").clicked();
                        discard = ui.button("Discard changes").clicked();
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| match self.account_edit.as_ref().and_then(|f| f.error.as_deref()) {
                            Some(error) => ui.add(egui::Label::new(RichText::new(error).size(13.0).color(t.danger)).wrap()),
                            None => ui.label(RichText::new("Unsaved changes").color(t.text_dim)),
                        });
                    });
                }));
            });
            close = ui.scope_builder(egui::UiBuilder::new().max_rect(corner), |ui| icons::button(ui, t, Icon::X, "Close settings (Esc)", true, false)).inner.clicked();
        });
        // Esc closes it unless a dialog or a menu over it takes the key.
        let esc = || ctx.memory(|m| m.top_modal_layer()).is_none() && !egui::Popup::is_any_open(ctx) && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if close || (self.settings_leave.is_none() && esc()) {
            goto = Some(None);
        }
        if let Some(target) = goto {
            if dirty {
                self.settings_leave = Some(target);
            } else {
                self.leave_settings_page(target);
            }
        }
        if discard {
            self.account_edit = None;
        }
        if save && let Some(form) = self.account_edit.take() {
            match self.save_account(&form) {
                Ok(serial) => {
                    self.settings_page = SettingsPage::Account(serial);
                    self.notice = Some(("Account saved".into(), std::time::Instant::now()));
                }
                Err(e) => self.account_edit = Some(NewAccount { error: Some(e), ..form }),
            }
        }
        if let Some(action) = key_action {
            self.key_action(action);
        }
        match calendar_page {
            Some(calendars::PageAction::Password(server)) => self.check_calendar_login(&server),
            Some(calendars::PageAction::AskRemove(urls)) => self.confirm_calendar_remove = Some(urls),
            Some(calendars::PageAction::Add) => self.calendar_action(calendars::CalendarAction::Add),
            None => {}
        }
        if let Some(code) = spell_pick {
            self.settings.spelling_language = code.clone();
            self.save_settings();
            self.want_dictionary(&code, true, true);
        }
        if let Some(code) = spell_remove
            && let Err(e) = self.dictionaries.remove(&code)
        {
            self.error = Some(e);
        }
        match (page_action, self.settings_page) {
            (Some(PageAction::Remove), SettingsPage::Account(serial)) => self.confirm_remove = Some(serial),
            (Some(PageAction::Test), SettingsPage::Account(serial)) => self.test_connection(Some(serial)),
            (Some(PageAction::Folders), SettingsPage::Account(serial)) => self.choose_folders(serial),
            _ => {}
        }
        if add {
            self.form = Some(NewAccount::default());
        }
        self.leave_dialog(ctx, t);
        if let Some(action) = filter_action {
            self.filter_page_action(action);
        }
        if let Some(action) = assistant_page {
            self.assistant_page_action(action);
        }
        if changed {
            self.save_settings();
        }
        if rescreen {
            self.rescreen();
        }
        if unlock_again {
            self.unlock_skipped = false;
        }
        if let Some(request) = vault_request {
            self.run_vault(request, ctx);
        }
    }

    /// Goes to another settings page, or closes Settings with `None`, dropping any unsaved account changes.
    fn leave_settings_page(&mut self, target: Option<SettingsPage>) {
        self.account_edit = None;
        match target {
            Some(page) => self.settings_page = page,
            None => self.show_settings = false,
        }
    }

    /// Asks before an account page with unsaved changes is left.
    fn leave_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(target) = self.settings_leave else { return };
        let name = self.account_edit.as_ref().and_then(|f| self.view(f.editing?)).map(|v| v.account.address().to_owned()).unwrap_or_default();
        let (mut confirm, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("settings_leave")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.8);
            ui.heading(format!("Discard changes to {name}?"));
            ui.label(RichText::new("What you changed on this page has not been saved.").color(t.text_dim));
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                confirm = ui.add(egui::Button::new(RichText::new("Discard changes").color(t.on_accent)).fill(t.danger)).clicked();
                cancel = ui.button("Keep editing").clicked();
            });
        });
        if confirm {
            self.leave_settings_page(target);
        }
        if confirm || cancel || modal.should_close() {
            self.settings_leave = None;
        }
    }

    /// The command palette: every command and folder, found by typing, run with Enter.
    fn palette_window(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(mut palette) = self.palette.take() else { return };
        let moving = !palette.moving.is_empty();
        let mut entries: Vec<(Entry, String, String)> = if moving { Vec::new() } else { Command::ALL.into_iter().filter(|c| *c != Command::Palette).map(|c| (Entry::Run(c), c.label().to_owned(), c.keys(ctx))).collect() };
        if let Some(view) = palette.moving.first().and_then(|id| self.view(self.serial_of(*id)?)).filter(|_| moving) {
            // Not the folder they are all in already; its whole path, as subfolders can share a name.
            let from: std::collections::HashSet<String> = palette.moving.iter().filter_map(|id| Some(self.archive.locate(*id).ok()??.folder)).collect();
            for (i, _) in views::folder_tree(&view.mailboxes).into_iter().filter(|&(i, _)| !(from.len() == 1 && from.contains(&view.mailboxes[i].name))) {
                let mailbox = &view.mailboxes[i];
                let name = views::folder_path(&mailbox.name, mailbox.role, mailbox.delimiter);
                entries.push((Entry::MoveTo(view.serial, i), name, String::new()));
            }
            // Also into the folders on this computer and of the other accounts.
            for other in self.here.iter().chain(&self.accounts).filter(|v| v.serial != view.serial && v.source.is_some()) {
                let place = if other.serial == LOCAL_SERIAL { "On this computer" } else { other.account.address() };
                for (i, _) in views::folder_tree(&other.mailboxes) {
                    let mailbox = &other.mailboxes[i];
                    entries.push((Entry::MoveTo(other.serial, i), format!("{place} › {}", views::folder_path(&mailbox.name, mailbox.role, mailbox.delimiter)), String::new()));
                }
            }
        }
        for view in self.accounts.iter().chain(self.here.as_ref()).filter(|_| !moving) {
            let place = if view.serial == LOCAL_SERIAL { "On this computer" } else { view.account.address() };
            for (i, _) in views::folder_tree(&view.mailboxes) {
                let mailbox = &view.mailboxes[i];
                entries.push((Entry::Folder(view.serial, i), format!("Go to {place} › {}", views::folder_title(&mailbox.name, mailbox.role, mailbox.delimiter)), String::new()));
            }
        }
        if !moving {
            for (i, search) in self.settings.saved_searches.iter().enumerate() {
                entries.push((Entry::Saved(i), format!("Go to saved search › {}", search.name), String::new()));
            }
        }
        entries.retain(|(_, label, _)| Command::matches(label, &palette.query));
        let why = |entry: &Entry| match entry {
            Entry::Run(c) => self.can(*c).err(),
            Entry::Folder(..) | Entry::MoveTo(..) | Entry::Saved(_) => None,
        };
        let last = entries.len().saturating_sub(1);
        if !palette.moved {
            palette.at = entries.iter().position(|(e, ..)| why(e).is_none()).unwrap_or(0);
        }
        // Only the arrows bring the chosen line into view, so scrolling with the wheel stays put.
        let mut follow = false;
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
            palette.at = (palette.at + 1).min(last);
            (palette.moved, follow) = (true, true);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
            palette.at = palette.at.saturating_sub(1);
            (palette.moved, follow) = (true, true);
        }
        // A page is the lines the list shows at once.
        let page = (PALETTE_LIST_H / (views::PALETTE_ROW_H + 2.0)).floor() as usize;
        if ctx.input(|i| i.key_pressed(egui::Key::PageDown)) {
            palette.at = (palette.at + page).min(last);
            (palette.moved, follow) = (true, true);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::PageUp)) {
            palette.at = palette.at.saturating_sub(page);
            (palette.moved, follow) = (true, true);
        }
        palette.at = palette.at.min(last);
        let mut chosen = ctx.input(|i| i.key_pressed(egui::Key::Enter)).then_some(palette.at).filter(|at| entries.get(*at).is_some_and(|(e, ..)| why(e).is_none()));
        let id = egui::Id::new("palette");
        let area = egui::Modal::default_area(id).anchor(egui::Align2::CENTER_TOP, vec2(0.0, 90.0));
        let modal = crate::views::modal(ctx, id).area(area).show(ctx, |ui| {
            ui.set_width(PALETTE_WIDTH);
            let before = palette.query.clone();
            // A row of fixed height: the box centres itself in whatever height it is given.
            ui.allocate_ui_with_layout(vec2(PALETTE_WIDTH, theme::CONTROL_H), Layout::left_to_right(Align::Center), |ui| {
                views::search_box(ui, t, &mut palette.query, if moving { "Move to the folder…" } else { "Type a command or a folder" }, PALETTE_WIDTH, true);
            });
            if palette.query != before {
                palette.moved = false;
            }
            ui.add_space(8.0);
            if entries.is_empty() {
                ui.label(RichText::new(if moving { "No folder matches." } else { "No command or folder matches." }).color(t.text_dim));
            }
            egui::ScrollArea::vertical().max_height(PALETTE_LIST_H).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                for (i, (entry, label, keys)) in entries.iter().enumerate() {
                    let reason = why(entry);
                    let row = views::palette_row(ui, t, label, keys, i == palette.at, reason.is_none());
                    if follow && i == palette.at {
                        row.scroll_to_me(None);
                    }
                    match reason {
                        Some(reason) => drop(row.on_hover_text(reason)),
                        None if row.clicked() => chosen = Some(i),
                        None => {}
                    }
                }
            });
            ui.add_space(6.0);
            let enter = if moving { "Enter to move" } else { "Enter to run" };
            ui.label(RichText::new(format!("↑ ↓ and Page Up/Down to choose  ·  {enter}  ·  Esc to close")).size(12.5).color(t.text_dim));
        });
        if let Some((entry, ..)) = chosen.and_then(|at| entries.get(at)) {
            match *entry {
                Entry::Run(command) => self.run(command),
                Entry::Folder(serial, index) => {
                    self.section = Section::Mail;
                    self.show_suspicious = false;
                    self.close_search();
                    self.select_mailbox(serial, index);
                }
                Entry::MoveTo(serial, index) => self.move_to_folder(palette.moving, serial, index),
                Entry::Saved(i) => self.open_saved_search(i),
            }
        } else if !modal.should_close() {
            self.palette = Some(palette);
        }
    }

    /// Confirms leaving a mailing list, naming where the request goes.
    fn assistant_page_action(&mut self, action: assistant::PageAction) {
        match action {
            assistant::PageAction::LoadModels => {
                self.assistant.loading = true;
                let settings = self.settings.assistant.clone();
                self.spawn(async move {
                    let models = move || -> Result<Vec<(String, String)>, String> {
                        let provider = settings.provider.ok_or("the assistant is off")?;
                        let key = beavermail_accounts::assistant_key(provider)?;
                        llm::models(&llm::Target { provider, url: settings.url, key, model: String::new() })
                    };
                    Event::AssistantModels(tokio::task::spawn_blocking(models).await.unwrap_or_else(|e| Err(e.to_string())))
                });
            }
            assistant::PageAction::ShowLog => {
                let vault = self.vault.clone();
                self.spawn(async move { Event::AssistantLog(tokio::task::spawn_blocking(move || assistant::read_log(&vault)).await.unwrap_or_else(|e| Err(e.to_string()))) });
            }
            assistant::PageAction::ClearLog => {
                if let Err(e) = assistant::clear_log(&self.vault) {
                    self.error = Some(format!("Could not delete the record: {e}"));
                }
                self.assistant.log = None;
            }
        }
    }

    /// Reads the conversation of `id` (nothing when `None`), then makes the request with `make` in the
    /// background, told who the user is: account `me`, and which messages came from their accounts. It
    /// comes back as [`Event::AssistantReady`].
    fn assistant_prepare(&mut self, purpose: assistant::Purpose, me: Option<u64>, id: Option<MessageId>, system: &'static str, make: impl FnOnce(&str, &[llm::Mail]) -> String + Send + 'static) {
        let me = me.and_then(|serial| self.view(serial)).map(|v| v.account.sender()).unwrap_or_default();
        let own: Vec<String> = self.accounts.iter().map(|v| v.account.address().trim().to_lowercase()).collect();
        let mut wanted = Vec::new();
        let mut source = None;
        if let Some(id) = id {
            let members = if self.threaded() { self.conversations.members(id).to_vec() } else { Vec::new() };
            let members = if members.is_empty() { vec![id] } else { members };
            wanted = members.into_iter().filter_map(|m| self.summary_of(m).map(|s| (m, compose::sender(s), s.received.clone(), own.contains(&s.address.trim().to_lowercase())))).collect();
            source = self.serial_of(id).and_then(|serial| self.view(serial)).and_then(|v| v.source.clone());
            if source.is_none() {
                return self.assistant_answer(purpose, Err("its account is not connected".into()));
            }
        }
        self.spawn(async move {
            let mut read = Vec::new();
            for (m, from, date, mine) in wanted {
                let Some(source) = &source else { break };
                match source.body(m).await {
                    Ok(body) => read.push((from, date, body.text, mine)),
                    Err(e) => return Event::Assistant(purpose, Err(format!("could not read a message of the conversation: {e}"))),
                }
            }
            let mails: Vec<llm::Mail> = read.iter().map(|(from, date, text, mine)| llm::Mail { from, date, text, mine: *mine }).collect();
            let input = make(&me, &mails);
            Event::AssistantReady(assistant::Prepared { purpose, system, input, messages: mails.len() })
        });
    }

    fn assistant_send(&mut self, prepared: assistant::Prepared) {
        let (vault, settings) = (self.vault.clone(), self.settings.assistant.clone());
        self.spawn(async move {
            let purpose = prepared.purpose.clone();
            let result = tokio::task::spawn_blocking(move || assistant::send(&vault, &settings, &prepared)).await.unwrap_or_else(|e| Err(e.to_string()));
            Event::Assistant(purpose, result)
        });
    }

    /// Puts the assistant's answer where it was asked for; an empty error means the user cancelled.
    fn assistant_answer(&mut self, purpose: assistant::Purpose, result: Result<String, String>) {
        match purpose {
            assistant::Purpose::Reply(draft) => {
                let Some(compose) = self.compose.as_mut().filter(|c| c.id == draft) else { return };
                compose.assisting = false;
                match result {
                    Ok(text) => compose.put_generated(&text),
                    Err(e) if !e.is_empty() => compose.error = Some(format!("The assistant could not write: {e}")),
                    Err(_) => {}
                }
            }
            assistant::Purpose::Summary(id) => match result {
                Err(e) if e.is_empty() => self.summary = None,
                result if self.summary.as_ref().is_some_and(|(of, _)| *of == id) => self.summary = Some((id, Some(result))),
                _ => {}
            },
        }
    }

    /// Asks the assistant to summarise the conversation of `id`.
    fn summarize(&mut self, id: MessageId) {
        self.summary = Some((id, None));
        let me = self.serial_of(id);
        self.assistant_prepare(assistant::Purpose::Summary(id), me, Some(id), llm::SUMMARY, llm::summary_input);
    }

    /// Asks before mail leaves for the assistant.
    fn assistant_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(send) = assistant::confirm(ctx, t, &self.settings.assistant, &mut self.assistant) else { return };
        let Some(prepared) = self.assistant.confirm.take() else { return };
        if send && std::mem::take(&mut self.assistant.trust) {
            self.settings.assistant.trusted = true;
            self.save_settings();
        }
        if send {
            self.assistant_send(prepared);
        } else {
            self.assistant_answer(prepared.purpose, Err(String::new()));
        }
    }

    fn unsubscribe_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some((who, way)) = self.confirm_unsubscribe.clone() else { return };
        let host = way.host();
        let (text, button) = match &way {
            unsubscribe::Method::Page(_) => (format!("The unsubscribe page of {host} opens in your browser. It may ask you to confirm there."), "Open unsubscribe page"),
            _ => (format!("BeaverMail asks {host} to stop sending you this mail. Nothing opens in your browser."), "Unsubscribe"),
        };
        let (mut confirm, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("confirm_unsubscribe")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.8);
            ui.heading(format!("Unsubscribe from {who}?"));
            ui.label(RichText::new(text).color(t.text_dim));
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                confirm = ui.add(egui::Button::new(RichText::new(button).color(t.on_accent)).fill(t.accent)).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if confirm {
            match way {
                unsubscribe::Method::OneClick(link) => self.spawn(async move {
                    let result = tokio::task::spawn_blocking(move || remote::one_click(&link)).await.unwrap_or_else(|e| Err(e.to_string()));
                    Event::Unsubscribed(who, result)
                }),
                unsubscribe::Method::Page(link) => ctx.open_url(egui::OpenUrl::new_tab(link)),
                unsubscribe::Method::Mail(..) => {}
            }
        }
        if confirm || cancel || modal.should_close() {
            self.confirm_unsubscribe = None;
        }
    }

    /// Opens the source of the open message in a tab of its own, or shows the one already open.
    fn view_source(&mut self, id: MessageId) {
        let at = match self.tabs.iter().position(|t| t.source && t.message.id == id) {
            Some(at) => at,
            None => {
                let (Some(serial), Some(message)) = (self.serial_of(id), self.summary_of(id).cloned()) else { return };
                self.tab_seq += 1;
                self.tabs.push(tabs::Tab { serial, message, role: self.role_of(id), pinned: true, source: true, opened: self.tab_seq });
                self.tabs.len() - 1
            }
        };
        self.activate(at);
    }

    /// A source tab is shown.
    fn showing_source(&self) -> bool {
        self.in_tab && self.source_view.as_ref().is_some_and(|v| Some(v.id) == self.message)
    }

    /// The source tab: the message as the server holds it, every header and part, to read, search or
    /// copy. The keys scroll it as they scroll a message, Left and Right along its long lines.
    fn source_page(&mut self, ui: &mut egui::Ui, t: &theme::Tokens) {
        let scroll = self.reader_scroll.take();
        let typing = ui.ctx().egui_wants_keyboard_input();
        let Some(view) = &mut self.source_view else { return };
        let mut copy = false;
        egui::CentralPanel::default().frame(egui::Frame::new().fill(t.surface).inner_margin(egui::Margin::symmetric(28, 20))).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.heading(if view.subject.trim().is_empty() { "(no subject)" } else { view.subject.as_str() });
                    let about = if view.size > 0 { format!("Message source  ·  {}", attachments::human_size(view.size as u64)) } else { "Message source".to_owned() };
                    ui.label(RichText::new(about).size(13.0).color(t.text_dim));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let ready = matches!(view.lines, Some(Ok(_)));
                    copy = ui.add_enabled(ready, egui::Button::new("Copy source")).on_hover_text("Copy every header and part, as the server holds them").clicked();
                    if ui.add_enabled(ready, egui::Button::new("Find…")).on_hover_text(Command::FindInSource.tip(ui.ctx())).clicked() {
                        view.find.get_or_insert_with(Find::default).focus = true;
                    }
                });
            });
            ui.add_space(12.0);
            let lines: &[String] = match &view.lines {
                None => {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(14.0));
                        ui.label(RichText::new("Loading the message…").color(t.text_dim));
                    });
                    return;
                }
                Some(Err(why)) => {
                    ui.label(RichText::new(format!("The message could not be read: {why}")).color(t.danger));
                    return;
                }
                Some(Ok(lines)) => lines,
            };
            if let Some(find) = &mut view.find {
                if find_bar(ui, t, find, lines) {
                    view.find = None;
                }
                ui.add_space(8.0);
            }
            let font = egui::FontId::monospace(13.0);
            let (row, glyph) = ui.fonts_mut(|f| (f.row_height(&font), f.glyph_width(&font, '0')));
            // The match to show: its line a third of the way down, its column in sight.
            let jump = view.find.as_mut().and_then(|f| if std::mem::take(&mut f.jump) { f.hits.get(f.at).copied() } else { None });
            let height = ui.available_height() - 16.0;
            let hits: &[(usize, usize, usize)] = view.find.as_ref().map_or(&[], |f| &f.hits);
            let current = view.find.as_ref().and_then(|f| f.hits.get(f.at).copied());
            egui::Frame::new().fill(t.input).stroke(egui::Stroke::new(1.0, t.border)).corner_radius(egui::CornerRadius::same(theme::CONTROL_RADIUS)).inner_margin(egui::Margin::symmetric(12, 8)).show(ui, |ui| {
                // Rows drawn only as they scroll into view: a message with attachments is megabytes of text.
                // No gap between lines, set before the area works out its height from it.
                ui.spacing_mut().item_spacing.y = 0.0;
                let mut area = egui::ScrollArea::both().id_salt(("source", view.id.0)).auto_shrink([false, false]);
                if let Some((line, start, _)) = jump {
                    let column = lines[line][..start].chars().count() as f32 * glyph;
                    area = area.vertical_scroll_offset((line as f32 * row - height / 3.0).max(0.0)).horizontal_scroll_offset((column - 120.0).max(0.0));
                }
                area.show_rows(ui, row, lines.len(), |ui, range| {
                    let page = (ui.clip_rect().height() - 48.0).max(48.0);
                    let sideways = if typing { 0.0 } else { ui.input(|i| f32::from(u8::from(i.key_pressed(egui::Key::ArrowLeft))) - f32::from(u8::from(i.key_pressed(egui::Key::ArrowRight)))) };
                    let down = match scroll {
                        Some(Scroll::Lines(n)) => -48.0 * n,
                        Some(Scroll::Pages(n)) => -page * n,
                        Some(Scroll::Edge(end)) => if end { -1e9 } else { 1e9 },
                        None => 0.0,
                    };
                    if down != 0.0 || sideways != 0.0 {
                        ui.scroll_with_delta(vec2(sideways * 96.0, down));
                    }
                    // Selected as the message's text is: from anywhere in the view, beside a line too
                    // (egui's labels start only on their own text, and have no Select all).
                    let select = &mut view.select;
                    let origin = ui.cursor().min - vec2(0.0, range.start as f32 * row);
                    let place = |ui: &egui::Ui, p: egui::Pos2| {
                        let Some(last) = lines.len().checked_sub(1) else { return (0, 0) };
                        let line = ((p.y - origin.y) / row).floor();
                        if line < 0.0 {
                            return (0, 0);
                        }
                        let line = (line as usize).min(last);
                        let galley = ui.painter().layout_no_wrap(lines[line].clone(), font.clone(), t.text);
                        (line, galley.cursor_from_pos(vec2(p.x - origin.x, row / 2.0)).index.0)
                    };
                    let response = ui.interact(ui.clip_rect(), egui::Id::new(("source_select", view.id.0)), egui::Sense::click_and_drag());
                    let pointer = ui.ctx().pointer_interact_pos();
                    let (pressed, held, shift) = ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.modifiers.shift));
                    if let Some(p) = pointer
                        && pressed
                        && response.is_pointer_button_down_on()
                    {
                        let at = place(ui, p);
                        if !(shift && select.anchor.is_some()) {
                            select.anchor = Some(at);
                        }
                        select.head = at;
                        select.dragging = true;
                    } else if select.dragging
                        && held
                        && let Some(p) = pointer
                    {
                        select.head = place(ui, p);
                        // Past the top or the bottom of the view, it scrolls on, faster the further the pointer is.
                        let clip = ui.clip_rect();
                        let past = if p.y < clip.top() { clip.top() - p.y } else { (clip.bottom() - p.y).min(0.0) };
                        if past != 0.0 {
                            ui.scroll_with_delta(vec2(0.0, past.clamp(-30.0, 30.0)));
                            ui.ctx().request_repaint();
                        }
                    }
                    if !held {
                        select.dragging = false;
                    }
                    if let Some(p) = pointer {
                        let (line, at) = place(ui, p);
                        if response.triple_clicked() {
                            (select.anchor, select.head) = (Some((line, 0)), (line, lines.get(line).map_or(0, |l| l.chars().count())));
                        } else if response.double_clicked() {
                            let word = body::word(&lines[line], at);
                            (select.anchor, select.head) = (Some((line, word.start)), (line, word.end));
                        }
                    }
                    if response.hovered() || select.dragging {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
                    }
                    if select.range().is_some() && ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy))) && ui.memory(|m| m.focused().is_none()) {
                        ui.ctx().copy_text(select.text(lines));
                    }
                    views::context_menu(&response, |ui| {
                        if ui.add_enabled(select.range().is_some(), egui::Button::new("Copy")).clicked() {
                            ui.ctx().copy_text(select.text(lines));
                        }
                        if ui.button("Select all").on_hover_text(Command::SelectAll.tip(ui.ctx())).clicked() {
                            *select = Selection::all(lines);
                        }
                    });
                    let first = hits.partition_point(|h| h.0 < range.start);
                    let mut hits = hits[first..].iter().peekable();
                    for (at, line) in lines[range.clone()].iter().enumerate().map(|(i, l)| (range.start + i, l)) {
                        let mut job = egui::text::LayoutJob::default();
                        let plain = egui::TextFormat::simple(font.clone(), t.text);
                        let mut from = 0;
                        while let Some(&&(l, start, end)) = hits.peek().filter(|h| h.0 == at) {
                            hits.next();
                            job.append(&line[from..start], 0.0, plain.clone());
                            let on = current == Some((l, start, end));
                            let (fill, color) = if on { (t.accent, t.on_accent) } else { (t.accent.gamma_multiply(0.3), t.text) };
                            job.append(&line[start..end], 0.0, egui::TextFormat { background: fill, ..egui::TextFormat::simple(font.clone(), color) });
                            from = end;
                        }
                        job.append(&line[from..], 0.0, plain);
                        let mut galley = ui.painter().layout_job(job);
                        let (rect, _) = ui.allocate_exact_size(vec2(galley.size().x, row), egui::Sense::hover());
                        if let Some(span) = select.span(at) {
                            let span = egui::text::CCursorRange::two(egui::text::CCursor::new(span.start), egui::text::CCursor::new(span.end.min(galley.end().index.0)));
                            egui::text_selection::visuals::paint_text_selection(&mut galley, ui.visuals(), &span, None);
                        }
                        ui.painter().galley(rect.min, galley, t.text);
                    }
                });
            });
        });
        if copy && let Some(Ok(lines)) = &view.lines {
            ui.ctx().copy_text(lines.join("\n"));
            self.notice = Some(("Source copied".into(), std::time::Instant::now()));
        }
    }

    /// Confirms blocking the sender of a message: the same as marking it as spam, asked for on any message.
    fn block_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(id) = self.confirm_block else { return };
        let Some(key) = self.summary_of(id).map(|m| screen::sender_key(&m.address)) else {
            self.confirm_block = None;
            return;
        };
        let who = key.trim_start_matches('@').to_owned();
        let later = if self.settings.hold_suspicious {
            "New mail from them is held apart from the Inbox."
        } else {
            "New mail from them still reaches the Inbox while holding suspicious mail is off in Settings."
        };
        let (mut confirm, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("confirm_block")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.8);
            ui.heading(format!("Block {who}?"));
            ui.label(RichText::new(format!("This message and their mail in this folder move to Spam. {later} Choose Not spam on any of their messages to undo it.")).color(t.text_dim));
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                confirm = ui.add(egui::Button::new(RichText::new("Block sender").color(t.on_accent)).fill(t.danger)).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if confirm {
            // The message itself too: from a tab or a search it may not be in the list shown.
            let mut ids: Vec<MessageId> = self.messages.iter().filter(|m| screen::sender_key(&m.address) == key).map(|m| m.id).collect();
            if !ids.contains(&id) {
                ids.push(id);
            }
            self.move_to_spam(&ids);
        }
        if confirm || cancel || modal.should_close() {
            self.confirm_block = None;
        }
    }

    /// Whether the message can go encrypted, worked out again when its sender or recipients change;
    /// while the user has not chosen, it is encrypted whenever it can be.
    fn check_encryption(&mut self, compose: &mut compose::Compose) {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (compose.from, compose.recipients()).hash(&mut hasher);
        let state = hasher.finish();
        if self.encryption_checked.as_ref().is_none_or(|(s, _)| *s != state) {
            let can = self.seal_keys(compose).map(|_| ());
            self.encryption_checked = Some((state, can));
        }
        if let Some((_, can)) = &self.encryption_checked {
            compose.can_encrypt = can.clone();
            if compose.encrypt_auto {
                compose.encrypt = can.is_ok();
            }
        }
    }

    /// The keys to encrypt the message with: the sender's own (signs it, and keeps a readable copy) and
    /// every recipient's, or why it cannot be encrypted.
    fn seal_keys(&mut self, compose: &compose::Compose) -> Result<beavermail_core::Seal, String> {
        let address = self.view(compose.from).map(|v| v.account.address().to_lowercase()).ok_or("The sending account is gone")?;
        let recipients = compose.recipients();
        if recipients.is_empty() {
            return Err(String::new());
        }
        let others: Vec<(String, bool)> = recipients.into_iter().filter(|(r, _)| *r != address).collect();
        // OpenPGP first, the way most people who encrypt write; S/MIME when everyone has a certificate.
        let openpgp = (|| {
            let secret = self.own_key(&address).ok_or_else(|| format!("Turn on encryption for {address} in Settings > Secure mail first"))?;
            let own = beavermail_crypto::public_key(&secret).ok_or("Your key could not be read")?;
            let (mut to, mut bcc) = (vec![own], Vec::new());
            for (recipient, blind) in &others {
                let key = self.archive.peer_key(recipient).ok().flatten().ok_or_else(|| format!("No key for {recipient} yet. It comes with their mail, once they use a program that encrypts."))?;
                if *blind { bcc.push(key) } else { to.push(key) }
            }
            Ok(beavermail_core::Seal::OpenPgp { secret, to, bcc })
        })();
        if openpgp.is_ok() {
            return openpgp;
        }
        let smime = (|| {
            let own = self.own_certificate(&address).ok_or(())?;
            let to = others.iter().map(|(r, _)| self.archive.peer_cert(r).ok().flatten().ok_or(())).collect::<Result<Vec<_>, ()>>()?;
            Ok::<_, ()>(beavermail_core::Seal::Smime { own, to })
        })();
        smime.or(openpgp)
    }

    /// Encryption to the user alone, for a draft kept on the server: with their OpenPGP key, else their certificate.
    fn seal_to_self(&mut self, address: &str) -> Option<beavermail_core::Seal> {
        if let Some(secret) = self.own_key(address) {
            let public = beavermail_crypto::public_key(&secret)?;
            return Some(beavermail_core::Seal::OpenPgp { secret, to: vec![public], bcc: Vec::new() });
        }
        self.own_certificate(address).map(|own| beavermail_core::Seal::Smime { own, to: Vec::new() })
    }

    /// A key or certificate of the user's, read from the vault once.
    fn key_file(&mut self, path: std::path::PathBuf) -> Option<Vec<u8>> {
        if !self.key_files.contains_key(&path) {
            let data = self.vault.read(&path).ok().flatten();
            self.key_files.insert(path.clone(), data);
        }
        self.key_files.get(&path).cloned().flatten()
    }

    /// Syncs the address book at `url`, or every one, in the background; one already syncing is left
    /// to finish.
    fn sync_contacts(&mut self, url: Option<&str>) {
        let books: Vec<beavermail_core::AddressBook> = self.settings.address_books.iter().filter(|b| !b.is_local() && url.is_none_or(|u| u == b.url)).cloned().collect();
        for book in books {
            if !self.contacts_syncing.insert(book.url.clone()) {
                continue;
            }
            let password = match store::book_password(&book) {
                Ok(password) => password,
                Err(e) => {
                    self.contacts_syncing.remove(&book.url);
                    self.error = Some(format!("Address book {}: {e}", book.name));
                    continue;
                }
            };
            let archive = self.archive.clone();
            self.spawn(async move {
                let url = book.url.clone();
                let result = tokio::task::spawn_blocking(move || beavermail_carddav::sync(&beavermail_carddav::Book::open(&book.url, &book.user, &password), &archive))
                    .await
                    .unwrap_or_else(|e| Err(MailError::Backend(e.to_string())));
                Event::ContactsSynced(url, result)
            });
        }
    }

    /// Asks the server in the "Add address book" dialog for its address books.
    fn find_books(&mut self) {
        let Some(form) = self.add_book.as_mut() else { return };
        let (server, user, password) = (form.server.trim().to_owned(), form.user.trim().to_owned(), form.password.clone());
        (form.finding, form.found) = (true, None);
        self.spawn(async move {
            let found = tokio::task::spawn_blocking(move || beavermail_carddav::Book::discover_all(&server, &user, &password).map_err(|e| e.to_string())).await.unwrap_or_else(|e| Err(e.to_string()));
            Event::BooksFound(found)
        });
    }

    /// Syncs the calendars (or the one at `url`) in the background; the one on this computer has no server.
    fn sync_calendars(&mut self, url: Option<&str>) {
        let all: Vec<beavermail_core::CalendarSource> = self.settings.calendars.iter().filter(|c| !c.is_local() && url.is_none_or(|u| u == c.url)).cloned().collect();
        for calendar in all {
            if !self.calendars_syncing.insert(calendar.url.clone()) {
                continue;
            }
            let password = match store::calendar_password(&calendar) {
                Ok(password) => password,
                Err(e) => {
                    self.calendars_syncing.remove(&calendar.url);
                    self.error = Some(format!("Calendar {}: {e}", calendar.name));
                    continue;
                }
            };
            let archive = self.archive.clone();
            self.spawn(async move {
                let url = calendar.url.clone();
                let open = beavermail_carddav::calendar::Calendar::open(&calendar.url, &calendar.user, &password);
                // One added before tasks were read here: its server is asked once whether it takes them.
                let ask = calendar.tasks.is_none();
                // On a thread of its own, which closing the app does not wait for: what changed here is
                // kept in the archive and sent again at the next start.
                let (tx, rx) = tokio::sync::oneshot::channel();
                std::thread::spawn(move || {
                    let holds = if ask { open.holds().ok() } else { None };
                    let _ = tx.send(beavermail_carddav::calendar::sync(&open, &archive).map(|done| (done, holds)));
                });
                let result = rx.await.unwrap_or_else(|e| Err(MailError::Backend(e.to_string())));
                Event::CalendarsSynced(url, result)
            });
        }
    }

    /// Asks the server in the "Add calendar" dialog for its calendars.
    /// The add dialog filled with the login of mail account `serial`, most often the same for its
    /// calendars and contacts: its address, the domain as the server (found on Find), its password.
    fn dav_login(&self, serial: Option<u64>) -> books::AddBook {
        let Some(account) = serial.and_then(|s| self.view(s)).map(|v| &v.account) else {
            return books::AddBook { focus_first: true, ..Default::default() };
        };
        let user = if account.email.is_empty() { account.user.clone() } else { account.email.clone() };
        let server = user.rsplit_once('@').map(|(_, d)| d.to_owned()).unwrap_or_default();
        let password = store::password(account).unwrap_or_default();
        books::AddBook { from: serial, server, user, password, focus_first: true, ..Default::default() }
    }

    fn find_calendars(&mut self) {
        let Some(form) = self.add_calendar.as_mut() else { return };
        let (server, user, password) = (form.server.trim().to_owned(), form.user.trim().to_owned(), form.password.clone());
        (form.finding, form.found) = (true, None);
        self.spawn(async move {
            let found = tokio::task::spawn_blocking(move || beavermail_carddav::calendar::Calendar::discover_all(&server, &user, &password).map_err(|e| e.to_string())).await.unwrap_or_else(|e| Err(e.to_string()));
            Event::CalendarsFound(found)
        });
    }

    /// Checks the password typed in Settings for calendar server `server` (as [`calendars::server`]
    /// names it) by asking it for its calendars; kept once the server takes it.
    fn check_calendar_login(&mut self, server: &str) {
        let Some(calendar) = self.settings.calendars.iter().find(|c| calendars::server(c) == server) else { return };
        let Some(login) = self.calendar_logins.get_mut(server) else { return };
        let (host, user, password) = (books::host(&calendar.url).to_owned(), calendar.user.clone(), login.password.clone());
        (login.checking, login.error) = (true, None);
        let server = server.to_owned();
        self.spawn(async move {
            let found = tokio::task::spawn_blocking(move || beavermail_carddav::calendar::Calendar::discover_all(&host, &user, &password).map(drop).map_err(|e| e.to_string())).await.unwrap_or_else(|e| Err(e.to_string()));
            Event::CalendarLogin(server, found)
        });
    }

    /// The calendar on this computer is always there: invitations accepted without a server go to it.
    /// The Message-IDs of the messages a task was made from.
    fn task_messages(&mut self) -> Arc<std::collections::HashSet<String>> {
        if let Some((version, ids)) = &self.task_message_ids
            && *version == self.calendar_version
        {
            return ids.clone();
        }
        let ids = Arc::new(self.archive.task_messages().unwrap_or_default());
        self.task_message_ids = Some((self.calendar_version, ids.clone()));
        ids
    }

    /// Opens the dialog to make a task of message `id`, or, when it has one already, that task.
    fn make_task_of(&mut self, id: MessageId) {
        let Some(summary) = self.summary_of(id).cloned() else { return };
        if !summary.message_id.is_empty()
            && let Some(task) = self.shown_tasks().iter().find(|s| s.task.message_id() == Some(summary.message_id.as_str())).map(|s| s.id)
        {
            self.section = Section::Tasks;
            self.task_filter = tasks::Filter::All;
            self.task_action(tasks::TaskAction::Open(task));
            return;
        }
        let list = match self.default_task_list() {
            Ok(list) => list,
            Err(e) => {
                self.error = Some(format!("{e}: in Tasks, New list."));
                return;
            }
        };
        let text = self.body.as_ref().filter(|_| self.message == Some(id)).map(|b| b.data.text.clone()).unwrap_or_default();
        let message_id = if summary.message_id.is_empty() { self.body.as_ref().filter(|_| self.message == Some(id)).map(|b| b.data.message_id.clone()).unwrap_or_default() } else { summary.message_id.clone() };
        self.task_from = Some(tasks::FromMessage::new(&summary.subject, &text, &message_id, &list));
    }

    /// Changes to tasks made here in the lists being synced now: closing waits for the server to take them.
    fn tasks_sending(&self) -> usize {
        self.calendars_syncing.iter().map(|url| self.archive.tasks(url).map_or(0, |all| all.iter().filter(|t| t.state != beavermail_store::CardState::Synced).count())).sum()
    }

    /// The task lists: a server's calendars that take tasks.
    fn task_lists(&self) -> Vec<tasks::List> {
        let calendars = &self.settings.calendars;
        calendars
            .iter()
            .enumerate()
            .filter(|(_, c)| c.tasks == Some(true) && !c.is_local())
            .map(|(at, c)| tasks::List { url: c.url.clone(), name: c.name.clone(), server: calendars::server(c), color: calendars::color(c, at), writable: !c.read_only, default: c.tasks_default })
            .collect()
    }

    /// The tasks of every list, but those moving to another list and those being deleted.
    fn shown_tasks(&mut self) -> Arc<Vec<tasks::Shown>> {
        if let Some((version, all)) = &self.task_cache
            && *version == self.calendar_version
        {
            return all.clone();
        }
        let lists = self.task_lists();
        let urls: Vec<String> = lists.iter().map(|l| l.url.clone()).collect();
        let hidden: std::collections::HashSet<i64> = self.task_moves.iter().map(|(_, old)| *old).chain(self.task_deleting.iter().flat_map(|(ids, ..)| ids.iter().copied())).collect();
        let all: Vec<tasks::Shown> = self
            .archive
            .shown_tasks(&urls)
            .unwrap_or_default()
            .into_iter()
            .filter(|s| !hidden.contains(&s.id))
            .filter_map(|s| Some(tasks::Shown { id: s.id, writable: lists.iter().any(|l| l.url == s.list && l.writable), task: beavermail_carddav::todo::parse(&s.ics)?, list: s.list }))
            .collect();
        let all = Arc::new(all);
        self.task_cache = Some((self.calendar_version, all.clone()));
        all
    }

    /// How many open tasks are due today or before, for the rail.
    fn tasks_due_today(&mut self) -> u32 {
        let today = chrono::Local::now().date_naive();
        if let Some((version, day, count)) = self.task_due
            && version == self.calendar_version
            && day == today
        {
            return count;
        }
        let now = chrono::Local::now().naive_local();
        let count = self.shown_tasks().iter().filter(|s| !s.task.done && matches!(tasks::group(&s.task, now), tasks::Group::Overdue | tasks::Group::Today)).count() as u32;
        self.task_due = Some((self.calendar_version, today, count));
        count
    }

    /// The list new tasks go to: the default one, else the first that can be written to.
    fn default_task_list(&self) -> Result<String, &'static str> {
        let lists = self.task_lists();
        if lists.is_empty() {
            return Err("No task list yet: make one first");
        }
        lists.iter().find(|l| l.default && l.writable).or_else(|| lists.iter().find(|l| l.writable)).map(|l| l.url.clone()).ok_or("Every task list is read-only")
    }

    /// Tasks of `list` changed here: shown at once, sent with a sync of the list (again after the one
    /// running, if any).
    fn tasks_changed(&mut self, list: &str) {
        self.calendar_version += 1;
        if self.calendars_syncing.contains(list) {
            self.tasks_resync.insert(list.to_owned());
        } else if !self.work_offline {
            self.sync_calendars(Some(list));
        }
    }

    /// A new task, kept here and sent at the next sync; its id.
    fn add_task(&mut self, title: &str, list: Option<String>, parent: Option<String>) -> Option<i64> {
        use beavermail_carddav::todo::{self, Edit};
        let url = match list.map_or_else(|| self.default_task_list().map_err(str::to_owned), Ok) {
            Ok(url) => url,
            Err(e) => {
                self.error = Some(e);
                return None;
            }
        };
        let uid = beavermail_carddav::new_uid();
        let mut edits = vec![Edit::summary(title)];
        if let Some(parent) = parent.as_deref() {
            edits.push(Edit::parent(Some(parent)));
        } else if self.task_filter == tasks::Filter::Today {
            edits.push(Edit::due(&Default::default(), Some(&tasks::due_when(chrono::Local::now().date_naive(), None))));
        }
        let ics = todo::new(&uid, &edits, chrono::Utc::now());
        self.keep_new_task(&url, &uid, &ics)
    }

    fn keep_new_task(&mut self, url: &str, uid: &str, ics: &str) -> Option<i64> {
        let href = beavermail_carddav::calendar::Calendar::open(url, "", "").new_href(uid);
        match self.archive.add_task(url, &href, ics, &beavermail_carddav::todo::fields(ics)) {
            Ok(id) => {
                self.tasks_changed(url);
                Some(id)
            }
            Err(e) => {
                self.error = Some(format!("Could not keep the task: {e}"));
                None
            }
        }
    }

    /// Makes `edits` to a task here; they go to the server with the next sync.
    fn change_task(&mut self, id: i64, edits: &[beavermail_carddav::todo::Edit]) {
        use beavermail_carddav::todo::{self, Edit};
        let Some(stored) = self.archive.task(id).ok().flatten() else { return };
        let ics = todo::apply(&stored.ics, edits, chrono::Utc::now());
        self.keep_changed_task(&stored.list, id, &ics, &Edit::touched(edits));
    }

    fn keep_changed_task(&mut self, list: &str, id: i64, ics: &str, touched: &[&str]) {
        if let Err(e) = self.archive.change_task(id, ics, &beavermail_carddav::todo::fields(ics), touched) {
            self.error = Some(format!("Could not change the task: {e}"));
            return;
        }
        self.tasks_changed(list);
    }

    /// Ticks a task done, or opens it again. A repeating one leaves a done copy of its own and moves on
    /// to its next date.
    fn tick_task(&mut self, id: i64) {
        use beavermail_carddav::todo::{self, Edit};
        let Some(stored) = self.archive.task(id).ok().flatten() else { return };
        let Some(task) = todo::parse(&stored.ics) else { return };
        let now = chrono::Utc::now();
        if task.done {
            self.task_ticked.remove(&id);
            return self.change_task(id, &[Edit::done(false, now)]);
        }
        if task.repeats() {
            let (copy, series) = todo::complete_repeating(&stored.ics, &beavermail_carddav::new_uid(), now);
            if let Some(copy_uid) = todo::parse(&copy).map(|t| t.uid) {
                self.keep_new_task(&stored.list, &copy_uid, &copy);
            }
            match series {
                Some(series) => self.keep_changed_task(&stored.list, id, &series, &["DUE", "DTSTART", "STATUS", "COMPLETED", "PERCENT-COMPLETE"]),
                None => self.change_task(id, &[Edit::done(true, now)]),
            }
            self.notice = Some(("Done: the next one is on the list".into(), std::time::Instant::now()));
            return;
        }
        self.task_ticked.insert(id, std::time::Instant::now());
        self.change_task(id, &[Edit::done(true, now)]);
    }

    /// A task and every task under it, in its list.
    fn task_and_subtasks(&mut self, id: i64) -> Vec<i64> {
        let all = self.shown_tasks();
        let mut out = vec![id];
        let mut at = 0;
        while at < out.len() {
            let Some(s) = all.iter().find(|s| s.id == out[at]) else { break };
            let (uid, list) = (s.task.uid.clone(), s.list.clone());
            for child in all.iter().filter(|c| c.list == list && c.task.parent.as_deref() == Some(uid.as_str())) {
                if !out.contains(&child.id) {
                    out.push(child.id);
                }
            }
            at += 1;
        }
        out
    }

    /// Moves a task and its subtasks to another list: copied there, and taken from here only once the
    /// copy is on the server.
    fn move_task(&mut self, id: i64, to: &str) {
        // shortcut: the moves are kept in memory; a restart before the copy is sent leaves the task in both lists, never in none.
        for one in self.task_and_subtasks(id) {
            let Some(stored) = self.archive.task(one).ok().flatten() else { continue };
            let uid = beavermail_carddav::todo::parse(&stored.ics).map(|t| t.uid).unwrap_or_else(beavermail_carddav::new_uid);
            if let Some(copy) = self.keep_new_task(to, &uid, &stored.ics) {
                self.task_moves.push((copy, one));
                if self.task_open == Some(one) {
                    self.task_open = Some(copy);
                }
            }
        }
        self.calendar_version += 1;
    }

    /// Takes the tasks moved away from their old list once their copy is on the server.
    fn finish_task_moves(&mut self) {
        let mut done = Vec::new();
        self.task_moves.retain(|(copy, old)| match self.archive.task(*copy).ok().flatten() {
            Some(c) if c.state == beavermail_store::CardState::Synced => {
                done.push(*old);
                false
            }
            Some(_) => true,
            // The copy is gone: the task stays where it was.
            None => false,
        });
        for old in done {
            if let Some(stored) = self.archive.task(old).ok().flatten() {
                let _ = self.archive.delete_task(old);
                self.tasks_changed(&stored.list);
            }
        }
    }

    /// Deletes tasks after the Undo time; those of an earlier deletion go now.
    fn start_task_delete(&mut self, ids: Vec<i64>, text: String) {
        self.finish_task_delete();
        if self.task_open.is_some_and(|open| ids.contains(&open)) {
            self.task_open = None;
        }
        self.task_deleting = Some((ids, std::time::Instant::now(), text));
        self.calendar_version += 1;
    }

    fn finish_task_delete(&mut self) {
        let Some((ids, ..)) = self.task_deleting.take() else { return };
        let mut lists = Vec::new();
        for id in ids {
            if let Some(stored) = self.archive.task(id).ok().flatten() {
                let _ = self.archive.delete_task(id);
                if !lists.contains(&stored.list) {
                    lists.push(stored.list);
                }
            }
        }
        for list in lists {
            self.tasks_changed(&list);
        }
        self.calendar_version += 1;
    }

    /// Makes a task list on the server of the dialog's choice, then syncs it as one of its calendars.
    fn make_task_list(&mut self, server: usize, name: String) {
        let sources: Vec<beavermail_core::CalendarSource> = self.task_servers();
        let Some(source) = sources.get(server).cloned() else { return };
        let password = match store::calendar_password(&source) {
            Ok(p) => p,
            Err(e) => {
                if let Some(form) = self.new_task_list.as_mut() {
                    form.error = Some(e);
                }
                return;
            }
        };
        if let Some(form) = self.new_task_list.as_mut() {
            (form.making, form.error) = (true, None);
        }
        let host = books::host(&source.url).to_owned();
        let user = source.user.clone();
        self.spawn(async move {
            let made = tokio::task::spawn_blocking(move || beavermail_carddav::calendar::Calendar::make_task_list(&host, &source.user, &password, &name).map_err(|e| e.to_string()))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            Event::TaskListMade(user, made)
        });
    }

    /// One calendar of each server, for the servers a task list can be made on.
    fn task_servers(&self) -> Vec<beavermail_core::CalendarSource> {
        let mut out: Vec<beavermail_core::CalendarSource> = Vec::new();
        for c in self.settings.calendars.iter().filter(|c| !c.is_local()) {
            if !out.iter().any(|o| calendars::server(o) == calendars::server(c)) {
                out.push(c.clone());
            }
        }
        out
    }

    /// Keeps what was typed in the title and notes of the task open, before another one opens.
    fn keep_task_typing(&mut self) {
        let id = self.task_edit.id;
        let Some(s) = self.shown_tasks().iter().find(|s| s.id == id && s.writable).cloned() else { return };
        let edits = self.task_edit.changes(&s.task);
        if !edits.is_empty() {
            self.change_task(id, &edits);
        }
    }

    fn task_action(&mut self, action: tasks::TaskAction) {
        use tasks::TaskAction as A;
        match action {
            A::Pick(filter) => {
                self.task_filter = filter;
                self.task_list.show_completed = false;
            }
            A::Open(id) => {
                self.keep_task_typing();
                if let Some(s) = self.shown_tasks().iter().find(|s| s.id == id) {
                    self.task_edit = tasks::Editing::of(s);
                }
                self.task_open = Some(id);
            }
            A::Close => {
                self.keep_task_typing();
                self.task_open = None;
            }
            A::Tick(id) => self.tick_task(id),
            A::Add { title, list, parent } => {
                self.add_task(&title, list, parent);
            }
            A::Change(id, edits) => self.change_task(id, &edits),
            A::Move(id, to) => self.move_task(id, &to),
            A::Delete(id) => {
                let ids = self.task_and_subtasks(id);
                let title = self.shown_tasks().iter().find(|s| s.id == id).map(|s| s.task.summary.trim().to_owned()).filter(|t| !t.is_empty()).unwrap_or_else(|| "this task".into());
                match ids.len() {
                    1 => self.start_task_delete(ids, "Task deleted".into()),
                    2 => self.confirm_task_delete = Some((ids, format!("Delete “{title}” and its subtask?"))),
                    n => self.confirm_task_delete = Some((ids, format!("Delete “{title}” and its {} subtasks?", n - 1))),
                }
            }
            A::DeleteCompleted(url) => {
                let ids: Vec<i64> = self.shown_tasks().iter().filter(|s| s.list == url && s.task.done && s.writable).map(|s| s.id).collect();
                let name = self.task_lists().into_iter().find(|l| l.url == url).map(|l| l.name).unwrap_or_default();
                if !ids.is_empty() {
                    let n = ids.len();
                    self.confirm_task_delete = Some((ids, if n == 1 { format!("Delete 1 completed task in {name}?") } else { format!("Delete {n} completed tasks in {name}?") }));
                }
            }
            A::Fold(uid) => {
                if !self.task_folded.remove(&uid) {
                    self.task_folded.insert(uid);
                }
            }
            A::ShowCompleted => self.task_list.show_completed = !self.task_list.show_completed,
            // Made by the list from a drop; nothing else sends it.
            A::Drop { .. } => {}
            A::Reorder(ids) => {
                // Numbered from the top, as other apps keep the order put by hand; only what changed is written.
                let all = self.shown_tasks();
                for (at, id) in ids.into_iter().enumerate() {
                    let order = (at as i64 + 1) * 1024;
                    if all.iter().any(|s| s.id == id && s.writable && s.task.sort != Some(order)) {
                        self.change_task(id, &[beavermail_carddav::todo::Edit::sort(order)]);
                    }
                }
            }
            A::OpenMessage(id) => match self.archive.message_by_id(&id).ok().flatten() {
                Some((key, hit)) => {
                    let Some(serial) = self.accounts.iter().find(|v| v.account.key() == key).map(|v| v.serial) else { return };
                    self.open_from(Section::Tasks, serial, &hit);
                }
                None => self.error = Some("The message this task was made from is not on this computer: deleted, or in an account not here.".into()),
            },
            A::NewList => self.new_task_list = Some(tasks::NewList::default()),
            A::MakeDefault(url) => {
                for c in &mut self.settings.calendars {
                    c.tasks_default = c.url == url;
                }
                self.save_settings();
                self.calendar_version += 1;
            }
            A::SyncNow => self.sync_calendars(None),
        }
    }

    /// The Tasks section: the views and lists on the left, the tasks in the middle, the task picked on the right.
    fn tasks_section(&mut self, ui: &mut egui::Ui, t: &theme::Tokens) {
        let all = self.shown_tasks();
        let lists = self.task_lists();
        // Ticked tasks leave the list after a moment; a second click within it opens them again.
        let now = std::time::Instant::now();
        self.task_ticked.retain(|_, at| now.duration_since(*at) < std::time::Duration::from_secs(3));
        if !self.task_ticked.is_empty() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
        }
        let keep: std::collections::HashSet<i64> = self.task_ticked.keys().copied().collect();
        if let tasks::Filter::List(url) = &self.task_filter
            && !lists.iter().any(|l| l.url == *url)
        {
            self.task_filter = tasks::Filter::Today;
        }
        let mut actions: Vec<tasks::TaskAction> = Vec::new();
        // The keys of the section: arrows through the tasks, Space ticks, Delete deletes, N or / to add one, Esc closes.
        let typing = ui.ctx().egui_wants_keyboard_input() || egui::Popup::is_any_open(ui.ctx());
        let dialogs = self.palette.is_some() || self.show_settings || self.confirm_task_delete.is_some() || self.new_task_list.is_some() || self.task_from.is_some();
        if !typing && !dialogs {
            let key = |k| ui.input(|i| i.key_pressed(k) && !i.modifiers.command && !i.modifiers.alt);
            let clock = chrono::Local::now().naive_local();
            let mut order: Vec<i64> = tasks::lines(&all, &self.task_filter, clock, &keep, &self.task_folded).iter().flat_map(|(_, rows)| rows.iter().map(|l| all[l.at].id)).collect();
            if self.task_list.show_completed {
                order.extend(tasks::completed(&all, &self.task_filter).into_iter().map(|i| all[i].id));
            }
            let at = self.task_open.and_then(|id| order.iter().position(|o| *o == id));
            let step = if key(egui::Key::ArrowDown) { Some(true) } else if key(egui::Key::ArrowUp) { Some(false) } else { None };
            if let Some(down) = step {
                let next = match at {
                    Some(at) if down => order.get(at + 1),
                    Some(at) => at.checked_sub(1).and_then(|p| order.get(p)),
                    None => order.first(),
                };
                if let Some(&next) = next {
                    actions.push(tasks::TaskAction::Open(next));
                    self.task_list.reveal = true;
                }
            }
            if key(egui::Key::Enter) && self.task_open.is_none()
                && let Some(&first) = order.first()
            {
                actions.push(tasks::TaskAction::Open(first));
            }
            if let Some(open) = self.task_open.filter(|id| all.iter().any(|s| s.id == *id && s.writable)) {
                if key(egui::Key::Space) {
                    actions.push(tasks::TaskAction::Tick(open));
                }
                if key(egui::Key::Delete) {
                    actions.push(tasks::TaskAction::Delete(open));
                }
            }
            if key(egui::Key::N) || ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Text(t) if t == "/"))) {
                // The key only goes to the field: its letter is not typed into it.
                ui.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Text(t) if matches!(t.as_str(), "n" | "N" | "/"))));
                ui.ctx().memory_mut(|m| m.request_focus(egui::Id::new(tasks::QUICK)));
            }
            if key(egui::Key::Escape) {
                self.task_open = None;
            }
        }
        // Title and notes typed in the task open are kept once their field is left.
        if let Some(open) = self.task_open.and_then(|id| all.iter().find(|s| s.id == id && s.id == self.task_edit.id)) {
            let edits = self.task_edit.pending(ui.ctx(), &open.task);
            if !edits.is_empty() && open.writable {
                actions.push(tasks::TaskAction::Change(open.id, edits));
            }
        }
        let clock = chrono::Local::now().naive_local();
        let counts = [tasks::Filter::Today, tasks::Filter::Overdue, tasks::Filter::Week, tasks::Filter::All].map(|f| tasks::lines(&all, &f, clock, &Default::default(), &Default::default()).iter().map(|(_, rows)| rows.len() as u32).sum());
        let mut open: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
        for s in all.iter().filter(|s| !s.task.done) {
            *open.entry(s.list.clone()).or_default() += 1;
        }
        let frame = egui::Frame::new().fill(t.bg).inner_margin(egui::Margin::same(12));
        egui::Panel::left("task_lists").frame(frame).default_size(250.0).size_range(220.0..=340.0).show(ui, |ui| {
            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                let add = egui::Button::image_and_text(Icon::Plus.image(icons::SIZE, t.text_dim), "New list");
                let servers = self.task_servers();
                if ui.add_enabled_ui(!servers.is_empty(), |ui| ui.add_sized([ui.available_width(), theme::CONTROL_H], add)).inner.on_hover_text("Make a task list on a calendar server").on_disabled_hover_text("Add a calendar server first, in Calendar").clicked() {
                    actions.push(tasks::TaskAction::NewList);
                }
                ui.add_space(4.0);
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        theme::dense(ui, self.settings.density);
                        if let Some(a) = tasks::sidebar(ui, t, &self.task_filter, &lists, counts, &open) {
                            actions.push(a);
                        }
                    });
                });
            });
        });
        let picked = self.task_open.and_then(|id| all.iter().find(|s| s.id == id).cloned());
        if self.task_open.is_some() && picked.is_none() {
            self.task_open = None;
        }
        if let Some(s) = &picked {
            if self.task_edit.id != s.id {
                self.keep_task_typing();
                self.task_edit = tasks::Editing::of(s);
            }
            let children: Vec<&tasks::Shown> = all.iter().filter(|c| c.list == s.list && c.task.parent.as_deref() == Some(s.task.uid.as_str()) && c.id != s.id).collect();
            let frame = egui::Frame::new().fill(t.surface).inner_margin(egui::Margin::same(24));
            egui::Panel::right("task").frame(frame).default_size(400.0).size_range(340.0..=600.0).show(ui, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    if let Some(a) = tasks::details(ui, t, s, &children, &lists, &mut self.task_edit) {
                        actions.push(a);
                    }
                });
            });
        }
        let frame = egui::Frame::new().fill(t.surface).inner_margin(egui::Margin::symmetric(24, 16));
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            if lists.is_empty() {
                let has_server = !self.task_servers().is_empty();
                let hint = if has_server { "Make a list on your calendar server: your phone and other apps see it too." } else { "Tasks live on a calendar server (CalDAV). Add one in Calendar, then make a list." };
                if views::empty_state(ui, t, "No task lists yet", hint, has_server.then_some("New list")) {
                    actions.push(tasks::TaskAction::NewList);
                }
                return;
            }
            ui.set_max_width(ui.available_width().min(820.0));
            let title = match &self.task_filter {
                tasks::Filter::List(url) => lists.iter().find(|l| l.url == *url).map_or_else(String::new, |l| l.name.clone()),
                f => f.title().to_owned(),
            };
            let can_add = match &self.task_filter {
                tasks::Filter::List(url) if !lists.iter().any(|l| l.url == *url && l.writable) => Err("Read-only list: nothing can be added"),
                tasks::Filter::List(_) => Ok(()),
                _ => self.default_task_list().map(drop),
            };
            if let Some(a) = tasks::list(ui, t, &self.task_filter, &title, &all, &lists, &mut self.task_list, self.task_open, &keep, &self.task_folded, can_add) {
                actions.push(a);
            }
        });
        for a in actions {
            self.task_action(a);
        }
    }

    /// The questions of the Tasks section: deleting tasks, making a list.
    fn task_dialogs(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let lists = self.task_lists();
        if let Some(made) = tasks::from_message_dialog(ctx, t, &mut self.task_from, &lists) {
            use beavermail_carddav::todo::{self, Edit};
            let uid = beavermail_carddav::new_uid();
            let mut edits = vec![Edit::summary(&made.title), Edit::description(&made.notes)];
            if !made.message_id.is_empty() {
                edits.push(Edit::message(&made.message_id));
            }
            let ics = todo::new(&uid, &edits, chrono::Utc::now());
            if self.keep_new_task(&made.list, &uid, &ics).is_some() {
                self.notice = Some(("Task made".into(), std::time::Instant::now()));
            }
        }
        let servers: Vec<String> = self.task_servers().iter().map(calendars::server).collect();
        if let Some((server, name)) = tasks::new_list_dialog(ctx, t, &mut self.new_task_list, &servers) {
            self.make_task_list(server, name);
        }
        let Some((ids, question)) = self.confirm_task_delete.clone() else { return };
        let (mut confirm, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("confirm_task_delete")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.85);
            ui.heading(&question);
            ui.label(RichText::new("They leave the list, on the server too. Undo is there for a few seconds.").color(t.text_dim));
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                let label = if ids.len() == 1 { "Delete task".to_owned() } else { format!("Delete {} tasks", ids.len()) };
                confirm = ui.add(egui::Button::new(RichText::new(label).color(t.on_accent)).fill(t.danger)).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if confirm {
            let text = if ids.len() == 1 { "Task deleted".to_owned() } else { format!("{} tasks deleted", ids.len()) };
            self.start_task_delete(ids, text);
        }
        if confirm || cancel || modal.should_close() {
            self.confirm_task_delete = None;
        }
    }

    /// The address book on this computer, made once; the contacts saved here before it existed become
    /// its cards. One an address book already has stays as it was, as its card is what shows.
    fn ensure_local_book(&mut self) {
        use beavermail_core::AddressBook;
        if !self.settings.address_books.iter().any(AddressBook::is_local) {
            let default = !self.settings.address_books.iter().any(|b| b.default);
            self.settings.address_books.insert(0, AddressBook { name: "On this computer".into(), url: AddressBook::LOCAL.into(), user: String::new(), default, read_only: false });
            self.save_settings();
        }
        if let Err(e) = move_saved_contacts(&self.archive) {
            self.error = Some(format!("Could not move the contacts saved on this computer to its address book: {e}"));
        }
    }

    fn ensure_local_calendar(&mut self) {
        if self.settings.calendars.iter().any(beavermail_core::CalendarSource::is_local) {
            return;
        }
        let default = !self.settings.calendars.iter().any(|c| c.default);
        let local = beavermail_core::CalendarSource { name: "On this computer".into(), url: beavermail_core::CalendarSource::LOCAL.into(), user: String::new(), color: String::new(), shown: true, default, read_only: false, events: true, tasks: Some(false), tasks_default: false };
        self.settings.calendars.insert(0, local);
        self.save_settings();
    }

    fn calendar_action(&mut self, action: calendars::CalendarAction) {
        use calendars::CalendarAction as A;
        match action {
            A::Add => self.add_calendar = Some(self.dav_login(self.accounts.first().map(|v| v.serial))),
            A::Added(chosen) => {
                let Some(form) = self.add_calendar.take() else { return };
                for found in chosen {
                    let calendar = beavermail_core::CalendarSource { name: found.name, url: found.url, user: form.user.trim().to_owned(), color: found.color, shown: true, default: false, read_only: !found.writable, events: found.events, tasks: Some(found.tasks), tasks_default: false };
                    if let Err(e) = store::set_calendar_password(&calendar, &form.password) {
                        self.error = Some(e);
                        return;
                    }
                    self.settings.calendars.push(calendar);
                }
                self.save_settings();
                self.calendar_version += 1;
                self.sync_calendars(None);
            }
            A::Toggle(url) => {
                if let Some(c) = self.settings.calendars.iter_mut().find(|c| c.url == url) {
                    c.shown = !c.shown;
                }
                self.save_settings();
            }
            A::MakeDefault(url) => {
                for c in &mut self.settings.calendars {
                    c.default = c.url == url;
                }
                self.save_settings();
            }
            A::SyncNow => self.sync_calendars(None),
            A::AskRemove(url) => self.confirm_calendar_remove = Some(vec![url]),
            A::Fold(key) => {
                if !self.settings.folded.remove(&key) {
                    self.settings.folded.insert(key);
                }
                self.save_settings();
            }
            A::Pick(day) => {
                self.calendar_day = day;
                self.calendar_morning = true;
            }
            A::Month(delta) => {
                let month = self.calendar_month;
                self.calendar_month = if delta < 0 { month - chrono::Months::new(1) } else { month + chrono::Months::new(1) };
            }
        }
    }

    /// No longer syncs the calendar at `url`: its events leave this computer, nothing changes on the server.
    fn remove_calendar(&mut self, url: &str) {
        let Some(at) = self.settings.calendars.iter().position(|c| c.url == url) else { return };
        let calendar = self.settings.calendars.remove(at);
        if let Err(e) = self.archive.forget_calendar(&calendar.url) {
            self.error = Some(format!("Could not forget the calendar's events: {e}"));
        }
        if !self.settings.calendars.iter().any(|c| c.user == calendar.user && books::host(&c.url) == books::host(&calendar.url)) {
            let _ = store::forget_calendar_password(&calendar);
        }
        if calendar.default
            && let Some(next) = self.settings.calendars.iter_mut().find(|c| !c.read_only && c.events)
        {
            next.default = true;
        }
        self.save_settings();
        self.calendar_version += 1;
        self.calendar_open = None;
    }

    /// Asks to close, move the data folder and start again; the move itself runs at the next start.
    fn data_move_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(Ok(plan)) = self.data_move.clone() else { return };
        let (mut confirm, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("confirm_data_move")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.85);
            ui.heading("Move the data folder?");
            let how = if plan.same_disk { "moves it".to_owned() } else { format!("copies {} there, removes the old folder", relocate::amount(plan.bytes)) };
            ui.label(RichText::new(format!("BeaverMail closes, {how} and starts again from {}.", plan.to.display())).color(t.text_dim));
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                confirm = ui.add(egui::Button::new(RichText::new("Move and restart").color(t.on_accent)).fill(t.accent)).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if confirm {
            self.settings.moving_to = plan.to.display().to_string();
            match store::save_settings(&self.settings) {
                Ok(()) => {
                    self.data_move = None;
                    RESTART.store(true, std::sync::atomic::Ordering::Relaxed);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Err(e) => self.data_move = Some(Err(e)),
            }
        }
        if cancel || modal.should_close() {
            self.data_move = None;
        }
    }

    fn calendar_remove_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(urls) = self.confirm_calendar_remove.clone() else { return };
        let chosen: Vec<&beavermail_core::CalendarSource> = self.settings.calendars.iter().filter(|c| urls.contains(&c.url)).collect();
        let name = match chosen.as_slice() {
            [one] => one.name.clone(),
            [first, ..] => format!("the {} calendars of {}", chosen.len(), calendars::server(first)),
            [] => String::new(),
        };
        let (mut confirm, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("confirm_calendar_remove")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.85);
            ui.heading(format!("Stop syncing {name}?"));
            let what = if urls.len() == 1 { "Its events leave" } else { "Their events and the saved password leave" };
            ui.label(RichText::new(format!("{what} BeaverMail. Nothing changes on the server.")).color(t.text_dim));
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                confirm = ui.add(egui::Button::new(RichText::new("Stop syncing").color(t.on_accent)).fill(t.danger)).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if confirm {
            for url in &urls {
                self.remove_calendar(url);
            }
        }
        if confirm || cancel || modal.should_close() {
            self.confirm_calendar_remove = None;
        }
    }

    /// Opens the dialog for a new event on `day`: at `minutes` past midnight when an hour was clicked,
    /// else at the next full hour today or nine o'clock another day; in the default calendar.
    fn new_event(&mut self, day: chrono::NaiveDate, minutes: Option<u32>) {
        self.ensure_local_calendar();
        let now = chrono::Local::now();
        let minutes = minutes.unwrap_or(if day == now.date_naive() { (chrono::Timelike::hour(&now) + 1).min(23) * 60 } else { 9 * 60 });
        let calendar = self.settings.calendars.iter().find(|c| c.default && !c.read_only && c.events).or_else(|| self.settings.calendars.iter().find(|c| c.is_local())).map(|c| c.url.clone()).unwrap_or_default();
        self.event_form = Some(event_form::EventForm::new(day, minutes, &calendar, (self.settings.reminder_timed, self.settings.reminder_all_day)));
    }

    /// Whether an event can be changed and deleted here, or why not. Only the user's own: not in a
    /// read-only calendar, not an invitation from someone else, not a meeting whose people would not be
    /// told; a repeating one can only be deleted (all of it) for now.
    fn event_can(&self, item: &calview::Item) -> (Result<(), &'static str>, Result<(), &'static str>) {
        let event = &item.occurrence.event;
        let own: Vec<String> = self.accounts.iter().map(|v| v.account.address().to_lowercase()).collect();
        if self.settings.calendars.iter().find(|c| c.url == item.calendar).is_none_or(|c| c.read_only) {
            let why = "A read-only calendar: it cannot be changed here";
            return (Err(why), Err(why));
        }
        if event.organizer.as_ref().is_some_and(|o| !own.contains(&o.email)) {
            let why = "An invitation: its organiser changes it. Answer it from its message";
            return (Err(why), Err(why));
        }
        if event.attendees.iter().any(|a| !own.contains(&a.email)) {
            let why = "A meeting with people invited: they would not be told of a change made here";
            return (Err(why), Err(why));
        }
        if !event.rules.is_empty() || !event.rdates.is_empty() || event.recurrence_id.is_some() {
            return (Err("A repeating event: it can only be deleted here, all of it, for now"), Ok(()));
        }
        (Ok(()), Ok(()))
    }

    /// The new-event dialog and the question before deleting one.
    fn event_dialogs(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let targets = event_targets(&self.settings.calendars);
        if let Some((form, draft)) = event_form::dialog(ctx, t, &mut self.event_form, &targets) {
            let (uid, old) = match &form.uid {
                Some(uid) => (uid.clone(), self.archive.events_with_uid(uid).unwrap_or_default().into_iter().next().map(|k| k.ics)),
                None => (beavermail_carddav::new_uid(), None),
            };
            if form.uid.is_some() && old.is_none() {
                self.error = Some("The event is no longer here: it was deleted meanwhile".into());
                return;
            }
            let ics = beavermail_carddav::ical::written(old.as_deref(), &uid, &draft, chrono::Utc::now());
            self.put_event(&uid, ics, Some(&form.calendar));
            // What the details showed is the old version.
            self.calendar_open = None;
            self.notice = Some((if form.uid.is_some() { "Changes saved" } else { "Event added" }.into(), std::time::Instant::now()));
        }
        let Some(uid) = self.confirm_event_delete.clone() else { return };
        let kept = self.archive.events_with_uid(&uid).unwrap_or_default().into_iter().next();
        let event = kept.as_ref().and_then(|k| beavermail_carddav::ical::parse(&k.ics).events.into_iter().find(|e| e.recurrence_id.is_none()));
        let title = event.as_ref().map(|e| e.summary.trim().to_owned()).filter(|s| !s.is_empty()).unwrap_or_else(|| "this event".into());
        let repeats = event.as_ref().is_some_and(|e| !e.rules.is_empty() || !e.rdates.is_empty());
        let local = kept.as_ref().is_some_and(|k| k.calendar == beavermail_core::CalendarSource::LOCAL);
        let (mut confirm, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("confirm_event_delete")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.85);
            ui.heading(format!("Delete {title}?"));
            let what = match (repeats, local) {
                (true, true) => "Every time it repeats goes.",
                (true, false) => "Every time it repeats goes, on the server too.",
                (false, true) => "It leaves your calendar.",
                (false, false) => "It leaves your calendar, on the server too.",
            };
            ui.label(RichText::new(what).color(t.text_dim));
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                confirm = ui.add(egui::Button::new(RichText::new("Delete event").color(t.on_accent)).fill(t.danger)).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if confirm {
            self.remove_event(&uid);
            self.calendar_open = None;
            self.notice = Some(("Event deleted".into(), std::time::Instant::now()));
        }
        if confirm || cancel || modal.should_close() {
            self.confirm_event_delete = None;
        }
    }

    /// What the calendars here say about the event of `ics`: whether one has it, the answer given, and
    /// what else happens at that time.
    fn invite_info(&mut self, ics: &str) -> (beavermail_carddav::ical::Calendar, calview::InviteInfo) {
        let calendar = beavermail_carddav::ical::parse(ics);
        let mut info = calview::InviteInfo::default();
        let Some(event) = calendar.events.iter().find(|e| e.recurrence_id.is_none()).or(calendar.events.first()).cloned() else { return (calendar, info) };
        let own: Vec<String> = self.accounts.iter().map(|v| v.account.address().to_lowercase()).collect();
        info.mine = calendar.method == "REPLY" && event.attendees.first().is_some_and(|a| own.contains(&a.email));
        for stored in self.archive.events_with_uid(&event.uid).unwrap_or_default() {
            info.in_calendar = true;
            let kept = beavermail_carddav::ical::parse(&stored.ics);
            info.answered = kept.events.iter().flat_map(|e| &e.attendees).find(|a| own.contains(&a.email)).map(|a| a.partstat.clone()).or(info.answered);
        }
        if let Some(start) = event.start.as_ref().and_then(beavermail_carddav::ical::When::utc) {
            let end = event.end.as_ref().and_then(beavermail_carddav::ical::When::utc).or_else(|| event.duration.map(|d| start + chrono::Duration::seconds(d))).unwrap_or(start);
            let day = start.with_timezone(&chrono::Local).date_naive();
            let days = (end - start).num_days() + 2;
            let busy = event.start.as_ref().is_some_and(|s| !s.date_only);
            info.conflicts = self
                .calendar_items(day, days)
                .iter()
                .filter(|i| busy && !i.occurrence.all_day && i.occurrence.uid != event.uid && i.occurrence.start < end && i.occurrence.end > start)
                .map(|i| i.occurrence.event.summary.clone())
                .collect();
        }
        (calendar, info)
    }

    /// Answers the invitation message `id` carries: the answer goes to the organiser through the Outbox
    /// (so it waits for the server if need be), and the event goes into a calendar here with it, or leaves
    /// them on Decline; a cancellation is removed, an event sent to add is added.
    fn answer_invitation(&mut self, id: MessageId, choice: calview::Invite) {
        let Some(ics) = self.body_of(id).and_then(|b| b.data.calendar.clone()) else { return };
        let Some(serial) = self.serial_of(id) else { return };
        let Some(account) = self.view(serial).map(|v| v.account.clone()) else { return };
        let calendar = beavermail_carddav::ical::parse(&ics);
        let Some(event) = calendar.events.iter().find(|e| e.recurrence_id.is_none()).or(calendar.events.first()).cloned() else { return };
        let me = account.address().to_lowercase();
        match choice {
            calview::Invite::Answer(partstat) => {
                if let Some(organizer) = event.organizer.as_ref().filter(|o| !o.email.is_empty())
                    && let Some(reply) = beavermail_carddav::ical::reply(&ics, &me, account.sender_name().unwrap_or_default(), partstat, chrono::Utc::now())
                {
                    let (word, verb) = match partstat {
                        "ACCEPTED" => ("Accepted", "accepted"),
                        "TENTATIVE" => ("Tentative", "tentatively accepted"),
                        _ => ("Declined", "declined"),
                    };
                    let name = account.sender_name().map_or_else(|| me.clone(), str::to_owned);
                    let draft = drafts::DraftData {
                        id: drafts::new_id(),
                        title: "Reply".into(),
                        to: beavermail_core::address_text(&organizer.name, &organizer.email),
                        subject: format!("{word}: {}", event.summary.trim()),
                        body: format!("{name} has {verb} this invitation: {}", event.summary.trim()),
                        updated: chrono::Local::now().timestamp(),
                        queued: true,
                        calendar: Some(reply),
                        ..Default::default()
                    };
                    match drafts::save(&self.vault, &account.key(), &draft) {
                        Ok(()) => {
                            self.read_drafts();
                            self.send_outbox(serial);
                        }
                        Err(e) => {
                            self.error = Some(format!("Could not send the answer: {e}"));
                            return;
                        }
                    }
                }
                // Declined too, it stays in the calendar with the answer (as servers keep it), so the
                // answer is remembered and can be changed; the views leave it out.
                self.put_event(&event.uid, beavermail_carddav::ical::with_answer(&ics, &me, partstat), None);
                let said = match partstat {
                    "ACCEPTED" => "Accepted: the organiser is told, and it is in your calendar",
                    "TENTATIVE" => "Answered maybe: the organiser is told, and it is in your calendar as tentative",
                    _ => "Declined: the organiser is told, and it leaves your calendar views",
                };
                self.notice = Some((said.into(), std::time::Instant::now()));
            }
            calview::Invite::Remove => self.remove_event(&event.uid),
            calview::Invite::Add => self.put_event(&event.uid, beavermail_carddav::ical::as_kept(&ics), None),
            calview::Invite::Show => self.show_event(&event.uid, None),
            calview::Invite::Open(_) => {}
        }
    }

    /// Shows the event with this UID in the Calendar section: its week, with its details open; the
    /// occurrence starting `at` (Unix seconds) when given, else its first.
    fn show_event(&mut self, uid: &str, at: Option<i64>) {
        let Some(kept) = self.archive.events_with_uid(uid).unwrap_or_default().into_iter().next() else { return };
        let events = beavermail_carddav::ical::parse(&kept.ics).events;
        let first = events.iter().find(|e| e.recurrence_id.is_none()).and_then(|e| e.start.as_ref()?.utc());
        let Some(start) = at.and_then(|at| chrono::DateTime::from_timestamp(at, 0)).or(first) else { return };
        let day = start.with_timezone(&chrono::Local).date_naive();
        if let Some(calendar) = self.settings.calendars.iter_mut().find(|c| c.url == kept.calendar && !c.shown) {
            calendar.shown = true; // a hidden calendar would hide it
            self.save_settings();
        }
        (self.section, self.calendar_view, self.calendar_day, self.calendar_morning) = (Section::Calendar, calview::View::Week, day, true);
        self.calendar_month = day.with_day(1).unwrap_or(day);
        let (from, days) = calview::range(calview::View::Week, day);
        // An all-day one starts at midnight UTC (see `When::utc`), its reminder at midnight here.
        let this = |o: &beavermail_carddav::calendar::Occurrence| at.is_none_or(|at| o.start.timestamp() == at || (o.all_day && o.start.date_naive() == day));
        self.calendar_open = self.calendar_items(from, days).iter().find(|i| i.occurrence.uid == uid && this(&i.occurrence)).cloned();
        self.calendar_anchor = None;
    }

    /// Looks for the reminders of events and tasks gone off since the last look (while the app was
    /// closed too): each is shown as the system's notification and kept in the panel until dismissed.
    /// Again when the next one is due, or the calendars changed.
    fn check_reminders(&mut self, ctx: &egui::Context) {
        // Locked, the archive reads as empty: the look waits, or it would skip and drop reminders.
        if self.vault.is_locked() {
            return;
        }
        let now = chrono::Utc::now();
        let secs = now.timestamp();
        if secs < self.reminders_next && self.reminders_version == Some(self.calendar_version) {
            ctx.request_repaint_after(std::time::Duration::from_secs((self.reminders_next - secs).clamp(1, 900) as u64));
            return;
        }
        use beavermail_carddav::ical::moment;
        let from = chrono::DateTime::from_timestamp(match self.settings.reminders_checked {
            0 => secs,
            checked => checked.min(secs),
        }, 0)
        .unwrap_or(now);
        let horizon = now + chrono::Duration::days(1);
        let mut next = secs + 15 * 60;
        let mut gone_off: Vec<beavermail_core::Reminder> = Vec::new();
        for events in self.alarmed_events().iter() {
            for (at, o) in beavermail_carddav::calendar::reminders(events, from, horizon) {
                if at > now {
                    next = next.min(at.timestamp());
                    continue;
                }
                // One missed while the app was closed, for an event over by now, is let go.
                if at.timestamp() < secs - 60 && o.end <= now {
                    continue;
                }
                let start = if o.all_day { moment(&beavermail_carddav::ical::When { value: o.start.format("%Y%m%d").to_string(), tzid: None, date_only: true }).unwrap_or(o.start) } else { o.start };
                gone_off.push(beavermail_core::Reminder { uid: o.uid, task: false, title: o.event.summary, start: start.timestamp(), all_day: o.all_day, at: at.timestamp(), snoozed: None });
            }
        }
        for s in self.shown_tasks().iter() {
            let Some(due) = s.task.due.as_ref().or(s.task.start.as_ref()) else { continue };
            for at in s.task.reminders(from, horizon) {
                if at > now {
                    next = next.min(at.timestamp());
                    continue;
                }
                let start = moment(due).map_or(at.timestamp(), |d| d.timestamp());
                gone_off.push(beavermail_core::Reminder { uid: s.task.uid.clone(), task: true, title: s.task.summary.clone(), start, all_day: due.date_only, at: at.timestamp(), snoozed: None });
            }
        }
        let mut changed = !gone_off.is_empty();
        let mut ring: Vec<beavermail_core::Reminder> = Vec::new();
        for r in &mut self.settings.reminders {
            match r.snoozed {
                Some(until) if until <= secs => {
                    r.snoozed = None;
                    changed = true;
                    ring.push(r.clone());
                }
                Some(until) => next = next.min(until),
                None => {}
            }
        }
        // The reminders of events and tasks deleted meanwhile go with them.
        if self.reminders_version != Some(self.calendar_version) {
            let tasks = self.shown_tasks();
            let before = self.settings.reminders.len();
            let archive = &self.archive;
            self.settings.reminders.retain(|r| if r.task { tasks.iter().any(|s| s.task.uid == r.uid) } else { archive.events_with_uid(&r.uid).is_ok_and(|e| !e.is_empty()) });
            changed |= self.settings.reminders.len() != before;
        }
        for r in gone_off {
            if !self.settings.reminders.iter().any(|k| k.uid == r.uid && k.start == r.start && k.at == r.at) {
                ring.push(r.clone());
                self.settings.reminders.push(r);
            }
        }
        (self.settings.reminders_checked, self.reminders_next, self.reminders_version) = (secs, next, Some(self.calendar_version));
        if changed {
            self.save_settings();
        }
        for r in ring {
            let (tx, ctx, uid, start, task) = (self.tx.clone(), ctx.clone(), r.uid.clone(), r.start, r.task);
            reminders::notify(&r, secs, move || {
                let _ = tx.send(Event::OpenReminder(uid, start, task));
                ctx.request_repaint();
            });
        }
        ctx.request_repaint_after(std::time::Duration::from_secs((next - secs).clamp(1, 900) as u64));
    }

    /// The events of every calendar that have reminders (but invitations declined), each calendar
    /// object as its events; read again when the calendars change.
    fn alarmed_events(&mut self) -> Arc<Vec<Vec<beavermail_carddav::ical::Event>>> {
        if let Some((version, all)) = &self.alarmed
            && *version == self.calendar_version
        {
            return all.clone();
        }
        let own: Vec<String> = self.accounts.iter().map(|v| v.account.address().to_lowercase()).collect();
        let has_alarm = |ics: &str| ics.as_bytes().windows(12).any(|w| w.eq_ignore_ascii_case(b"BEGIN:VALARM"));
        let mut all = Vec::new();
        for calendar in &self.settings.calendars {
            for stored in self.archive.events(&calendar.url).unwrap_or_default().into_iter().filter(|e| has_alarm(&e.ics)) {
                let events = beavermail_carddav::ical::parse(&stored.ics).events;
                if !events.iter().any(|e| e.attendees.iter().any(|a| a.partstat == "DECLINED" && own.contains(&a.email))) {
                    all.push(events);
                }
            }
        }
        let all = Arc::new(all);
        self.alarmed = Some((self.calendar_version, all.clone()));
        all
    }

    /// Opens a reminder's event (the occurrence it is for) or task.
    fn open_reminder(&mut self, uid: &str, start: i64, task: bool) {
        if !task {
            return self.show_event(uid, Some(start));
        }
        let Some(s) = self.shown_tasks().iter().find(|s| s.task.uid == uid).cloned() else {
            self.notice = Some(("This task is no longer here".into(), std::time::Instant::now()));
            return;
        };
        (self.section, self.task_filter) = (Section::Tasks, tasks::Filter::List(s.list.clone()));
        self.task_action(tasks::TaskAction::Open(s.id));
    }

    /// The panel of the reminders gone off, at the bottom right.
    fn reminders_panel(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let now = chrono::Utc::now().timestamp();
        let Some(act) = reminders::panel(ctx, t, &self.settings.reminders, now) else { return };
        match act {
            reminders::Act::Open(i) => {
                let r = self.settings.reminders[i].clone();
                self.open_reminder(&r.uid, r.start, r.task);
            }
            reminders::Act::Snooze(i, seconds) => {
                self.settings.reminders[i].snoozed = Some(now + seconds);
                self.reminders_next = self.reminders_next.min(now + seconds);
            }
            reminders::Act::Dismiss(i) => {
                self.settings.reminders.remove(i);
            }
            reminders::Act::DismissAll => self.settings.reminders.retain(|r| r.snoozed.is_some_and(|s| s > now)),
        }
        self.save_settings();
    }

    /// Keeps an event in the calendar that has it already (an update), else in `into` when given and
    /// writable, else in the default calendar (the one on this computer when there is no other): on the
    /// server first, then here.
    fn put_event(&mut self, uid: &str, ics: String, into: Option<&str>) {
        self.ensure_local_calendar();
        let span = beavermail_carddav::calendar::span(&ics);
        let (calendar, href, etag) = match self.archive.events_with_uid(uid).unwrap_or_default().into_iter().next() {
            Some(kept) => (kept.calendar, kept.href, Some(kept.etag)),
            None => {
                let chosen = into.and_then(|url| self.settings.calendars.iter().find(|c| c.url == url && !c.read_only && c.events));
                let target = chosen.or_else(|| self.settings.calendars.iter().find(|c| c.default && !c.read_only && c.events)).or_else(|| self.settings.calendars.iter().find(|c| c.is_local())).cloned();
                let Some(target) = target else { return };
                let href = if target.is_local() { format!("{uid}.ics") } else { beavermail_carddav::calendar::Calendar::open(&target.url, "", "").new_href(uid) };
                (target.url, href, None)
            }
        };
        let Some(source) = self.settings.calendars.iter().find(|c| c.url == calendar).cloned() else { return };
        if source.is_local() {
            if let Err(e) = self.archive.put_event(&calendar, &href, "", &ics, &span) {
                self.error = Some(format!("Could not keep the event: {e}"));
            }
            self.calendar_version += 1;
            return;
        }
        let password = match store::calendar_password(&source) {
            Ok(p) => p,
            Err(e) => return self.error = Some(format!("Calendar {}: {e}", source.name)),
        };
        let archive = self.archive.clone();
        self.spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                let open = beavermail_carddav::calendar::Calendar::open(&source.url, &source.user, &password);
                match open.put(&href, &ics, etag.as_deref().filter(|e| !e.is_empty()))? {
                    // Without the server's new version, the next sync reads it again.
                    beavermail_carddav::Written::Done(etag) => archive.put_event(&source.url, &href, &etag.unwrap_or_default(), &ics, &span),
                    beavermail_carddav::Written::Conflict => Err(MailError::Backend("the event changed on the server meanwhile; try again after the next sync".into())),
                }
            })
            .await
            .unwrap_or_else(|e| Err(MailError::Backend(e.to_string())));
            Event::CalendarWritten(result)
        });
    }

    /// Takes the event with this UID out of every calendar here that has it, on the server too.
    fn remove_event(&mut self, uid: &str) {
        for kept in self.archive.events_with_uid(uid).unwrap_or_default() {
            let Some(source) = self.settings.calendars.iter().find(|c| c.url == kept.calendar).cloned() else { continue };
            if source.is_local() {
                let _ = self.archive.forget_event(&kept.calendar, &kept.href);
                self.calendar_version += 1;
                continue;
            }
            let Ok(password) = store::calendar_password(&source) else { continue };
            let archive = self.archive.clone();
            self.spawn(async move {
                let result = tokio::task::spawn_blocking(move || {
                    let open = beavermail_carddav::calendar::Calendar::open(&source.url, &source.user, &password);
                    match open.delete(&kept.href, &kept.etag)? {
                        beavermail_carddav::Written::Done(_) => archive.forget_event(&kept.calendar, &kept.href),
                        beavermail_carddav::Written::Conflict => Err(MailError::Backend("the event changed on the server meanwhile; try again after the next sync".into())),
                    }
                })
                .await
                .unwrap_or_else(|e| Err(MailError::Backend(e.to_string())));
                Event::CalendarWritten(result)
            });
        }
    }

    /// The occurrences of the calendars shown in `days` days from `from`, worked out once per range
    /// and kept while nothing changes.
    fn calendar_items(&mut self, from: chrono::NaiveDate, days: i64) -> Arc<Vec<calview::Item>> {
        let shown: Vec<(usize, &beavermail_core::CalendarSource)> = self.settings.calendars.iter().enumerate().filter(|(_, c)| c.shown).collect();
        let key = (from, days, shown.iter().map(|(_, c)| c.url.as_str()).collect::<Vec<_>>().join(" "), self.calendar_version);
        if let Some((_, items)) = self.calendar_cache.iter().find(|(k, _)| *k == key) {
            return items.clone();
        }
        let (start, end) = (calview::midnight(from), calview::midnight(from + chrono::Duration::days(days)));
        let urls: Vec<String> = shown.iter().map(|(_, c)| c.url.clone()).collect();
        let own: Vec<String> = self.accounts.iter().map(|v| v.account.address().to_lowercase()).collect();
        let mut items = Vec::new();
        for stored in self.archive.events_between(&urls, start.timestamp(), end.timestamp()).unwrap_or_default() {
            let Some((at, calendar)) = shown.iter().find(|(_, c)| c.url == stored.calendar) else { continue };
            let color = calendars::color(calendar, *at);
            let events = beavermail_carddav::ical::parse(&stored.ics).events;
            // An invitation declined stays in its calendar with the answer, out of sight.
            if events.iter().any(|e| e.attendees.iter().any(|a| a.partstat == "DECLINED" && own.contains(&a.email))) {
                continue;
            }
            items.extend(beavermail_carddav::calendar::occurrences(&events, start, end).into_iter().map(|occurrence| calview::Item { occurrence, calendar: stored.calendar.clone(), color }));
        }
        items.sort_by_key(|i| (i.occurrence.start, i.occurrence.end));
        let items = Arc::new(items);
        self.calendar_cache.retain(|(k, _)| k.3 == key.3);
        self.calendar_cache.truncate(3);
        self.calendar_cache.push((key, items.clone()));
        items
    }

    /// The details of the event open, over the view beside it (the view does not move, so a second
    /// click lands where the first did), as other calendars show them. Closed with its X, Esc or a
    /// click elsewhere; `clicked_event` when this frame's click opened one. Returns a link to open.
    fn event_details(&mut self, ctx: &egui::Context, t: &theme::Tokens, clicked_event: bool) -> Option<String> {
        const WIDTH: f32 = 380.0;
        let item = self.calendar_open.clone()?;
        let name = self.settings.calendars.iter().find(|c| c.url == item.calendar).map(|c| c.name.clone()).unwrap_or_default();
        let can = self.event_can(&item);
        let (mut close, mut act, mut url) = (false, None, None);
        let id = egui::Id::new("event_details");
        let screen = ctx.content_rect().shrink(12.0);
        let height = ctx.memory(|m| m.area_rect(id)).map_or(320.0, |r| r.height());
        // Right of the event when there is room, else left of it; with no event drawn, at the right.
        let pos = match self.calendar_anchor {
            Some(r) if r.right() + 8.0 + WIDTH <= screen.right() => pos2(r.right() + 8.0, r.top()),
            Some(r) => pos2((r.left() - 8.0 - WIDTH).max(screen.left()), r.top()),
            None => pos2(screen.right() - WIDTH, screen.top() + 110.0),
        };
        // Clear of the status bar at the bottom.
        let pos = pos2(pos.x, pos.y.min(screen.bottom() - theme::CONTROL_H - 14.0 - height).max(screen.top()));
        let shown = egui::Area::new(id).order(egui::Order::Foreground).fixed_pos(pos).show(ctx, |ui| {
            egui::Frame::popup(ui.style()).inner_margin(egui::Margin::same(20)).show(ui, |ui| {
                ui.set_width(WIDTH - 40.0);
                egui::ScrollArea::vertical().max_height(screen.height() - 40.0).min_scrolled_height(screen.height() - 40.0).show(ui, |ui| {
                    url = calview::details(ui, t, &item, &name, can, &mut close, &mut act);
                });
            });
        });
        // A click elsewhere closes it, but not one in the dialogs it opens, nor the one that opened it.
        let elsewhere = ctx.input(|i| i.pointer.any_click() && i.pointer.interact_pos().is_some_and(|p| !shown.response.rect.contains(p)));
        if close || (elsewhere && !clicked_event && self.event_form.is_none() && self.confirm_event_delete.is_none()) {
            self.calendar_open = None;
        }
        match act {
            Some(calview::EventAction::Edit) => self.event_form = Some(event_form::EventForm::editing(&item)),
            Some(calview::EventAction::Delete) => self.confirm_event_delete = Some(item.occurrence.uid.clone()),
            None => {}
        }
        url
    }

    /// The Calendar section, laid out as Mail: the month and the calendars on the left, the view in the
    /// middle, an event's details over it, beside the event.
    fn calendar_section(&mut self, ui: &mut egui::Ui, t: &theme::Tokens) {
        self.ensure_local_calendar();
        let today = chrono::Local::now().date_naive();
        let day_before = self.calendar_day;
        let typing = ui.ctx().egui_wants_keyboard_input() || egui::Popup::is_any_open(ui.ctx());
        let mut action = None;
        // The keys of the section: T today, left and right for the previous and next range, W, M and A for the views.
        if !typing && self.add_calendar.is_none() && self.confirm_calendar_remove.is_none() && self.event_form.is_none() && self.confirm_event_delete.is_none() && self.palette.is_none() && !self.show_settings {
            let key = |k| ui.input(|i| i.key_pressed(k) && !i.modifiers.command && !i.modifiers.alt);
            let step = match self.calendar_view {
                calview::View::Week => 7,
                calview::View::Month => 0,
                calview::View::Agenda => 30,
            };
            let shift = |day: chrono::NaiveDate, back: bool| match (step, back) {
                (0, false) => day + chrono::Months::new(1),
                (0, true) => day - chrono::Months::new(1),
                (n, false) => day + chrono::Duration::days(n),
                (n, true) => day - chrono::Duration::days(n),
            };
            if key(egui::Key::T) {
                self.calendar_day = today;
                self.calendar_morning = true;
            }
            if key(egui::Key::N) {
                self.new_event(self.calendar_day, None);
            }
            if key(egui::Key::ArrowLeft) {
                self.calendar_day = shift(self.calendar_day, true);
            }
            if key(egui::Key::ArrowRight) {
                self.calendar_day = shift(self.calendar_day, false);
            }
            for (k, view) in [(egui::Key::W, calview::View::Week), (egui::Key::M, calview::View::Month), (egui::Key::A, calview::View::Agenda)] {
                if key(k) {
                    self.calendar_view = view;
                    self.calendar_morning = true;
                }
            }
            if key(egui::Key::Escape) {
                self.calendar_open = None;
            }
        }
        let mini_from = calendars::week_start(self.calendar_month);
        let busy: std::collections::HashSet<chrono::NaiveDate> = {
            let items = self.calendar_items(mini_from, 42);
            (0..42).map(|d| mini_from + chrono::Duration::days(d)).filter(|day| items.iter().any(|i| i.on(*day))).collect()
        };
        let frame = egui::Frame::new().fill(t.bg).inner_margin(egui::Margin::same(12));
        egui::Panel::left("calendars").frame(frame).default_size(260.0).size_range(230.0..=340.0).show(ui, |ui| {
            if let Some(a) = calendars::mini_month(ui, t, self.calendar_month, self.calendar_day, today, &busy) {
                action = Some(a);
            }
            ui.add_space(12.0);
            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                let add = egui::Button::image_and_text(Icon::Plus.image(icons::SIZE, t.text_dim), "Add calendar");
                if ui.add_sized([ui.available_width(), theme::CONTROL_H], add).on_hover_text("See your events from a CalDAV server").clicked() {
                    action = Some(calendars::CalendarAction::Add);
                }
                ui.add_space(4.0);
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        theme::dense(ui, self.settings.density);
                        if let Some(a) = calendars::section(ui, t, &self.settings.calendars.iter().filter(|c| c.events).cloned().collect::<Vec<_>>(), &self.calendars_syncing, &self.settings.folded) {
                            action = Some(a);
                        }
                    });
                });
            });
        });
        let (from, days) = calview::range(self.calendar_view, self.calendar_day);
        let items = self.calendar_items(from, days);
        let (mut view_action, mut new_event) = (None, false);
        let frame = egui::Frame::new().fill(t.surface).inner_margin(egui::Margin { left: 16, right: 16, top: 12, bottom: 8 });
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            let (title, week) = calview::title(self.calendar_view, self.calendar_day);
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).size(22.0).family(theme::bold()).color(t.text));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let new = egui::Button::image_and_text(Icon::Plus.image(icons::SIZE, t.on_accent), RichText::new("New event").color(t.on_accent)).fill(t.accent);
                    if ui.add(new).on_hover_text("Add an event (N)").clicked() {
                        new_event = true;
                    }
                    ui.add_space(8.0);
                    if ui.button("Today").on_hover_text("Back to today (T)").clicked() {
                        self.calendar_day = today;
                        self.calendar_morning = true;
                    }
                    for (view, name, k) in [(calview::View::Agenda, "Agenda", "A"), (calview::View::Month, "Month", "M"), (calview::View::Week, "Week", "W")] {
                        if ui.selectable_label(self.calendar_view == view, name).on_hover_text(format!("{name} ({k})")).clicked() {
                            self.calendar_view = view;
                            self.calendar_morning = true;
                        }
                    }
                    ui.add_space(8.0);
                    let step = |day: chrono::NaiveDate, view: calview::View, back: bool| match (view, back) {
                        (calview::View::Month, false) => day + chrono::Months::new(1),
                        (calview::View::Month, true) => day - chrono::Months::new(1),
                        (calview::View::Week, b) => day + chrono::Duration::days(if b { -7 } else { 7 }),
                        (calview::View::Agenda, b) => day + chrono::Duration::days(if b { -30 } else { 30 }),
                    };
                    if icons::button(ui, t, Icon::ChevronRight, "Next (→)", true, false).clicked() {
                        self.calendar_day = step(self.calendar_day, self.calendar_view, false);
                    }
                    if icons::button(ui, t, Icon::ChevronLeft, "Previous (←)", true, false).clicked() {
                        self.calendar_day = step(self.calendar_day, self.calendar_view, true);
                    }
                    if !week.is_empty() {
                        ui.label(RichText::new(week).size(13.0).color(t.text_dim));
                    }
                });
            });
            ui.add_space(8.0);
            view_action = match self.calendar_view {
                calview::View::Week => calview::week(ui, t, from, &items, today, std::mem::take(&mut self.calendar_morning)),
                calview::View::Month => calview::month(ui, t, from, self.calendar_day.month(), &items, today),
                calview::View::Agenda => calview::agenda(ui, t, from, days, &items, today),
            };
        });
        let clicked_event = matches!(view_action, Some(calview::ViewAction::Open(..) | calview::ViewAction::Edit(..)));
        match view_action {
            Some(calview::ViewAction::Open(at, rect)) => (self.calendar_open, self.calendar_anchor) = (items.get(at).cloned(), Some(rect)),
            Some(calview::ViewAction::Edit(at, rect)) => {
                (self.calendar_open, self.calendar_anchor) = (items.get(at).cloned(), Some(rect));
                if let Some(item) = self.calendar_open.clone() {
                    match self.event_can(&item).0 {
                        Ok(()) => self.event_form = Some(event_form::EventForm::editing(&item)),
                        Err(why) => self.notice = Some((why.to_owned(), std::time::Instant::now())),
                    }
                }
            }
            Some(calview::ViewAction::Day(day)) => {
                (self.calendar_day, self.calendar_view, self.calendar_morning) = (day, calview::View::Week, true);
            }
            // With an event's details open, a click on an empty time only closes them, as elsewhere.
            Some(calview::ViewAction::New(_, _)) if self.calendar_open.is_some() => self.calendar_open = None,
            Some(calview::ViewAction::New(day, minutes)) => self.new_event(day, Some(minutes)),
            None => {}
        }
        if new_event {
            self.new_event(self.calendar_day, None);
        }
        let url = self.event_details(ui.ctx(), t, clicked_event);
        if let Some(a) = action {
            self.calendar_action(a);
        }
        // The month on the left follows the day shown when another range is chosen.
        if self.calendar_day != day_before {
            self.calendar_month = self.calendar_day.with_day(1).unwrap_or(self.calendar_month);
        }
        if let Some(url) = url {
            ui.ctx().open_url(egui::OpenUrl::new_tab(url));
        }
    }

    fn book_action(&mut self, action: books::BookAction) {
        use books::BookAction as A;
        match action {
            A::Open => self.add_book = Some(self.dav_login(self.accounts.first().map(|v| v.serial))),
            A::Find => self.find_books(),
            A::Login(serial) => self.add_book = Some(self.dav_login(serial)),
            A::Show(url) => self.contacts_shown = url,
            A::Import(book) => self.spawn(async move {
                let file = rfd::AsyncFileDialog::new().set_title("Import contacts").add_filter("Contacts", &["vcf", "vcard", "csv"]).pick_file().await;
                let read = match file {
                    Some(file) => Some((file.file_name(), String::from_utf8_lossy(&file.read().await).into_owned())),
                    None => None,
                };
                Event::ContactsFile(book, read)
            }),
            A::Fold(key) => {
                if !self.settings.folded.remove(&key) {
                    self.settings.folded.insert(key);
                }
                self.save_settings();
            }
            A::Add(chosen) => {
                let Some(form) = self.add_book.take() else { return };
                for found in chosen {
                    // The first writable one becomes the default, if none is yet.
                    let default = found.writable && !self.settings.address_books.iter().any(|b| b.default);
                    let book = beavermail_core::AddressBook { name: found.name, url: found.url, user: form.user.trim().to_owned(), default, read_only: !found.writable };
                    if let Err(e) = store::set_book_password(&book, &form.password) {
                        self.error = Some(e);
                        return;
                    }
                    self.settings.address_books.push(book);
                }
                self.save_settings();
                self.sync_contacts(None);
            }
            A::MakeDefault(url) => {
                for book in &mut self.settings.address_books {
                    book.default = book.url == url;
                }
                self.save_settings();
            }
            A::AskRemove(url) => self.confirm_book_remove = Some(url),
            A::SyncNow => {
                self.contacts_synced = Some(std::time::Instant::now());
                self.sync_contacts(None);
            }
            // Out of a read-only address book a contact can only be copied.
            A::Dropped(card, url) => self.put_card_in(card.id, &url, !card.read_only),
        }
    }

    /// The address books other than `book` a card of it can go to: those that can be written.
    fn card_targets(&self, book: &str) -> Vec<(String, String)> {
        let books = &self.settings.address_books;
        books.iter().filter(|b| b.url != book && !b.read_only).map(|b| (b.url.clone(), books::label(b, books))).collect()
    }

    /// Puts card `id` in address book `to`: moved (`out`), the same card under the same UID, gone from
    /// its own; else a copy under a UID of its own. Both address books are synced, and a card shown
    /// of it shows it where it went.
    fn put_card_in(&mut self, id: i64, to: &str, out: bool) {
        let Some(stored) = self.archive.card(id).ok().flatten() else { return };
        let uid = match beavermail_carddav::vcard::parse(&stored.vcard).uid {
            uid if out && !uid.is_empty() => uid,
            _ => beavermail_carddav::new_uid(),
        };
        let text = beavermail_carddav::vcard::with_uid(&stored.vcard, &uid);
        let href = beavermail_carddav::new_href(to, &uid);
        let verb = if out { "move" } else { "copy" };
        if let Err(e) = self.archive.add_card(to, &href, &text, &beavermail_carddav::fields(&text)) {
            self.error = Some(format!("Could not {verb} the contact: {e}"));
            return;
        }
        if out && let Err(e) = self.archive.delete_card(id) {
            self.error = Some(format!("The contact was copied but not taken out of {}: {e}", self.settings.address_books.iter().find(|b| b.url == stored.book).map_or("its address book".to_owned(), |b| books::label(b, &self.settings.address_books))));
        }
        self.address_book = None;
        self.sync_book(to);
        if out {
            self.sync_book(&stored.book);
            let moved = self.archive.cards(to).ok().and_then(|cards| cards.into_iter().find(|c| c.href == href)).map(|c| c.id);
            if self.contact_pane.as_ref().is_some_and(|c| c.book_card == Some(id)) {
                self.contact_pane = moved.and_then(|m| self.load_book_card(m));
            }
            if self.card.as_ref().is_some_and(|c| c.book_card == Some(id)) {
                self.card = moved.and_then(|m| self.load_book_card(m));
            }
        }
        let name = self.settings.address_books.iter().find(|b| b.url == to).map_or_else(String::new, |b| books::label(b, &self.settings.address_books));
        self.notice = Some((format!("{} {} to {name}", if stored.name.is_empty() { "Contact" } else { stored.name.as_str() }, if out { "moved" } else { "copied" }), std::time::Instant::now()));
    }

    /// No longer syncs the address book at `url`: its cards leave this computer, nothing changes on the server.
    fn remove_book(&mut self, url: &str) {
        let Some(at) = self.settings.address_books.iter().position(|b| b.url == url) else { return };
        let book = self.settings.address_books.remove(at);
        if let Err(e) = self.archive.forget_book(&book.url) {
            self.error = Some(format!("Could not forget the address book's contacts: {e}"));
        }
        // The password is shared by the books of one server and login: it goes with the last of them.
        if !self.settings.address_books.iter().any(|b| b.user == book.user && books::host(&b.url) == books::host(&book.url)) {
            let _ = store::forget_book_password(&book);
        }
        if book.default
            && let Some(next) = self.settings.address_books.iter_mut().find(|b| !b.read_only)
        {
            next.default = true;
        }
        self.save_settings();
        self.address_book = None;
        self.contact_pane = None;
        if self.contacts_shown.as_deref() == Some(url) {
            self.contacts_shown = None;
        }
    }

    fn book_remove_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(url) = self.confirm_book_remove.clone() else { return };
        let name = self.settings.address_books.iter().find(|b| b.url == url).map(|b| if b.name.is_empty() { books::host(&b.url).to_owned() } else { b.name.clone() }).unwrap_or_default();
        let (mut confirm, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("confirm_book_remove")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.85);
            ui.heading(format!("Stop syncing {name}?"));
            ui.label(RichText::new("Its contacts leave BeaverMail. Nothing changes on the server.").color(t.text_dim));
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                confirm = ui.add(egui::Button::new(RichText::new("Stop syncing").color(t.on_accent)).fill(t.danger)).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if confirm {
            self.remove_book(&url);
        }
        if confirm || cancel || modal.should_close() {
            self.confirm_book_remove = None;
        }
    }

    /// The address's own OpenPGP key.
    fn own_key(&mut self, address: &str) -> Option<Vec<u8>> {
        self.key_file(beavermail_crypto::key_path(address))
    }

    /// The address's own S/MIME certificate with its key.
    fn own_certificate(&mut self, address: &str) -> Option<Vec<u8>> {
        self.key_file(beavermail_crypto::certificate_path(address))
    }

    /// Keeps the address's own OpenPGP key, or (`certificate`) its S/MIME certificate, in the vault. A
    /// key's public half is also the key its own messages are checked with.
    fn keep_key(&mut self, address: &str, certificate: bool, data: Vec<u8>) {
        let address = address.trim().to_lowercase();
        let path = if certificate { beavermail_crypto::certificate_path(&address) } else { beavermail_crypto::key_path(&address) };
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("key");
        let retired = beavermail_crypto::retired_dir(&path).join(format!("{}.{ext}", chrono::Utc::now().timestamp_millis()));
        let current = self.vault.read(&path).ok().flatten().filter(|old| *old != data);
        // One older than the current (a backup of a replaced one): kept only to open the mail sent to it.
        let earlier = current.as_ref().is_some_and(|old| matches!((beavermail_crypto::made_at(&data), beavermail_crypto::made_at(old)), (Some(new), Some(now)) if new < now));
        if earlier {
            self.key_dialogs.unlock = None;
            let _ = self.archive.retry_sealed(); // read again at the next sync: losing it only waits for another key change
            return match self.vault.write(&retired, &data) {
                Ok(()) => self.notice = Some((format!("Added as an earlier {}: mail encrypted to it opens again", if certificate { "certificate" } else { "key" }), std::time::Instant::now())),
                Err(e) => self.error = Some(format!("Could not keep the key: {e}")),
            };
        }
        // The one it replaces is kept: mail encrypted to it must still open.
        if let Some(old) = current
            && let Err(e) = self.vault.write(&retired, &old)
        {
            self.error = Some(format!("Could not keep the key it replaces: {e}"));
            return;
        }
        if let Err(e) = self.vault.write(&path, &data) {
            self.error = Some(format!("Could not keep the key: {e}"));
            return;
        }
        if let Some(public) = beavermail_crypto::public_key(&data).filter(|_| !certificate) {
            let now = chrono::Local::now().timestamp();
            let _ = self.archive.learn_peer_key(&address, &public, now);
        }
        let _ = self.archive.retry_sealed(); // as above
        self.key_files.insert(path, Some(data));
        self.encryption_checked = None;
        self.key_dialogs.unlock = None;
        let told = if certificate { "Your certificate is imported" } else { "Your key is ready" };
        self.notice = Some((told.to_owned(), std::time::Instant::now()));
    }

    fn key_action(&mut self, action: encryption::KeyAction) {
        use encryption::KeyAction as A;
        match action {
            A::TurnOn(address) => {
                let name = self.accounts.iter().find(|v| v.account.address().eq_ignore_ascii_case(&address)).and_then(|v| v.account.sender_name().map(str::to_owned)).unwrap_or_default();
                match beavermail_crypto::generate(&name, &address) {
                    Ok(secret) => {
                        self.keep_key(&address, false, secret);
                        // Right away, while it is on the user's mind: a key only here is lost with the computer.
                        self.key_dialogs.backup = Some(encryption::Backup::new(address));
                    }
                    Err(e) => self.error = Some(format!("Could not make a key: {e}")),
                }
            }
            A::Import(address) => self.spawn(async move {
                let file = match rfd::AsyncFileDialog::new().set_title("Import a key or certificate").add_filter("OpenPGP key or S/MIME certificate", &["asc", "key", "gpg", "pgp", "p12", "pfx"]).pick_file().await {
                    Some(file) => Some((file.file_name(), file.read().await)),
                    None => None,
                };
                Event::KeyFile(address, file)
            }),
            A::Unlock(address, password) => {
                let Some(unlock) = self.key_dialogs.unlock.as_mut() else { return };
                let certificate = unlock.certificate;
                match import_file(&unlock.file, certificate, Some(&password)) {
                    Ok(data) => self.keep_key(&address, certificate, data),
                    Err(e) => unlock.error = Some(import_error(&e).to_owned()),
                }
            }
            A::AskBackup(address) => self.key_dialogs.backup = Some(encryption::Backup::new(address)),
            A::SaveBackup(address, code) => {
                let Some(secret) = self.own_key(&address) else { return };
                let backup = match beavermail_crypto::export(&secret, &code) {
                    Ok(backup) => backup,
                    Err(e) => return self.error = Some(format!("Could not back up the key: {e}")),
                };
                let name = format!("{}-key-backup.asc", address.replace('@', "-at-"));
                self.spawn(async move {
                    let Some(target) = rfd::AsyncFileDialog::new().set_title("Save the key backup").set_file_name(&name).save_file().await else { return Event::Saved(Ok(None)) };
                    let path = target.path().to_path_buf();
                    match std::fs::write(&path, backup) {
                        Ok(()) => Event::Saved(Ok(Some(format!("Key backup saved to {}", path.display())))),
                        Err(e) => Event::Saved(Err(format!("{}: {e}", path.display()))),
                    }
                });
            }
            A::AskRemove(address, certificate) => self.key_dialogs.remove = Some((address, certificate)),
            A::Remove(address, certificate) => {
                let path = if certificate { beavermail_crypto::certificate_path(&address) } else { beavermail_crypto::key_path(&address) };
                match self.vault.remove(&path).and_then(|()| self.vault.remove_dir(&beavermail_crypto::retired_dir(&path))) {
                    Ok(()) => self.notice = Some((if certificate { "The certificate is removed from this computer" } else { "The key is removed from this computer" }.to_owned(), std::time::Instant::now())),
                    Err(e) => self.error = Some(format!("Could not remove it: {e}")),
                }
                self.key_files.remove(&path);
                self.encryption_checked = None;
            }
        }
    }

    /// Opens the card of `address`; `name` is how the message showing it names them, for someone the
    /// archive does not know yet.
    fn open_card(&mut self, address: &str, name: &str) {
        self.card = self.load_card(address, name);
    }

    /// Someone's card as the archive knows them, with their latest conversations.
    fn load_card(&self, address: &str, name: &str) -> Option<card::Card> {
        // Someone the address book has opens as its card, with what it keeps of them.
        match self.archive.card_with_email(address).ok().flatten() {
            Some(stored) => self.load_book_card(stored.id),
            None => self.load_contact(address, name),
        }
    }

    /// A card of a synced address book: its name, notes, addresses and phones, with the conversations
    /// with its first address.
    fn load_book_card(&self, id: i64) -> Option<card::Card> {
        let stored = self.archive.card(id).ok().flatten()?;
        let first = stored.emails.first().cloned().unwrap_or_default();
        let mut card = self.load_contact(&first, &stored.name).unwrap_or_else(|| card::Card::new(beavermail_store::ContactCard::default(), Vec::new()));
        (card.data.name, card.data.notes, card.data.saved) = (stored.name.clone(), stored.note.clone(), true);
        (card.name, card.notes, card.book_card) = (stored.name.clone(), stored.note.clone(), Some(id));
        let books = &self.settings.address_books;
        card.details = Some(beavermail_carddav::vcard::details(&stored.vcard));
        card.read_only = books.iter().any(|b| b.url == stored.book && b.read_only);
        card.local = stored.book == beavermail_core::AddressBook::LOCAL;
        card.book = books.iter().find(|b| b.url == stored.book).map(|b| books::label(b, books)).unwrap_or_default();
        // The other address books with one of their addresses: the same person twice, kept apart.
        let others = self.archive.address_book().unwrap_or_default().into_iter().filter(|c| c.book != stored.book && c.emails.iter().any(|e| stored.emails.contains(e)));
        card.also_in = others.filter_map(|c| books.iter().find(|b| b.url == c.book).map(|b| books::label(b, books))).collect();
        card.also_in.dedup();
        card.can_add = false;
        card.targets = self.card_targets(&stored.book);
        Some(card)
    }

    /// Someone by address, as their saved contact or as mail knows them.
    fn load_contact(&self, address: &str, name: &str) -> Option<card::Card> {
        let address = address.trim().to_lowercase();
        if address.is_empty() {
            return None;
        }
        let data = self.archive.contact_card(&address).ok().flatten().unwrap_or_else(|| beavermail_store::ContactCard {
            name: if name.contains('@') { String::new() } else { name.trim().to_owned() },
            address: address.clone(),
            ..Default::default()
        });
        let keys: Vec<(String, u64)> = self.accounts.iter().map(|v| (v.account.key(), v.serial)).collect();
        let recent = self.archive.messages_with(&address, 12).unwrap_or_default().into_iter().filter_map(|(key, hit)| Some((keys.iter().find(|(k, _)| *k == key)?.1, hit))).collect();
        let mut card = card::Card::new(data, recent);
        card.can_add = self.server_book().is_some();
        Some(card)
    }

    fn card_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(card) = self.card.as_mut() else { return };
        if let Some(action) = card::show(ctx, t, card) {
            self.card_action(action, false);
        }
    }

    /// Does what was asked on a card: the dialog's, or (`inline`) the one in the Contacts section.
    fn card_action(&mut self, action: card::CardAction, inline: bool) {
        let Some(card) = (if inline { self.contact_pane.as_ref() } else { self.card.as_ref() }) else { return };
        let (address, name, notes, book_card, editing) = (card.data.address.clone(), card.name.clone(), card.notes.clone(), card.book_card, card.editing.clone());
        let reload = |app: &mut Self| {
            let fresh = match book_card {
                Some(id) => app.load_book_card(id),
                None => app.load_card(&address, &name),
            };
            *(if inline { &mut app.contact_pane } else { &mut app.card }) = fresh;
        };
        match action {
            // A card of the address book: changed there, and sent at once.
            card::CardAction::Save if book_card.is_some() => {
                let (Some(stored), Some(editing)) = (book_card.and_then(|id| self.archive.card(id).ok().flatten()), editing) else { return };
                let text = beavermail_carddav::vcard::apply(&stored.vcard, &editing);
                if let Err(e) = self.archive.edit_card(stored.id, &text, &beavermail_carddav::fields(&text)) {
                    self.error = Some(format!("Could not change the contact: {e}"));
                    return;
                }
                self.address_book = None;
                self.sync_book(&stored.book);
                reload(self);
            }
            card::CardAction::Remove if book_card.is_some() => self.confirm_card_delete = book_card,
            card::CardAction::AddToBook => {
                if self.add_to_book(self.server_book(), &address, &name, &notes) {
                    reload(self);
                }
            }
            // Someone not in an address book: kept on this computer only. Only "Add to address book"
            // sends someone to the server, so no one gets there by accident.
            card::CardAction::Save => {
                if self.add_to_book(Some(beavermail_core::AddressBook::LOCAL.to_owned()), &address, &name, &notes) {
                    reload(self);
                }
            }
            card::CardAction::Remove => {}
            card::CardAction::MoveTo(url) => {
                if let Some(id) = book_card {
                    self.put_card_in(id, &url, true);
                }
            }
            card::CardAction::CopyTo(url) => {
                if let Some(id) = book_card {
                    self.put_card_in(id, &url, false);
                }
            }
            card::CardAction::Export => {
                let text = match book_card.and_then(|id| self.archive.card(id).ok().flatten()) {
                    Some(stored) => stored.vcard,
                    None => beavermail_carddav::vcard::new_card(&beavermail_carddav::new_uid(), &name, std::slice::from_ref(&address), &notes),
                };
                let file_name = format!("{}.vcf", attachments::safe_name(if name.trim().is_empty() { &address } else { &name }));
                self.spawn(async move {
                    let Some(file) = rfd::AsyncFileDialog::new().set_title("Export contact").add_filter("vCard", &["vcf"]).set_file_name(&file_name).save_file().await else { return Event::Saved(Ok(None)) };
                    Event::Saved(std::fs::write(file.path(), text).map(|()| Some(format!("Saved to {}", file.path().display()))).map_err(|e| format!("{}: {e}", file.path().display())))
                });
            }
            card::CardAction::Write => {
                if !inline {
                    self.card = None;
                }
                let to = beavermail_core::address_text(name.trim(), &address);
                self.new_message_to(&format!("{to}, "));
            }
            card::CardAction::Open(i) => {
                let Some((serial, hit)) = card.recent.get(i).cloned() else { return };
                self.card = None;
                self.show_settings = false;
                self.open_from(self.section, serial, &hit);
            }
            card::CardAction::Close => self.card = None,
            // An edit left with its changes discarded: on to what left it.
            card::CardAction::Left(how) => match how {
                card::Leave::Close => self.card = None,
                card::Leave::Open(id) => self.contact_pane = self.load_book_card(id),
                card::Leave::NewContact => self.new_contact = Some((String::new(), String::new())),
                card::Leave::Quit => self.ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                card::Leave::Cancel => {}
            },
            card::CardAction::SaveAndQuit => {
                self.card_action(card::CardAction::Save, inline);
                // Saved: the card shown again is no longer edited. Not saved, the error says why and the app stays.
                let shown = if inline { self.contact_pane.as_ref() } else { self.card.as_ref() };
                if shown.is_none_or(|c| c.editing.is_none()) {
                    self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            card::CardAction::PickPhoto => self.spawn(async move {
                let Some(file) = rfd::AsyncFileDialog::new().set_title("Choose a photo").add_filter("Picture", &["jpg", "jpeg", "png"]).pick_file().await else { return Event::ContactPhoto(None) };
                let bytes = file.read().await;
                Event::ContactPhoto(Some(tokio::task::spawn_blocking(move || card::shrink(&bytes)).await.unwrap_or_else(|e| Err(e.to_string()))))
            }),
        }
    }

    /// Puts someone in the default address book, sent at once; false when it could not.
    fn add_to_book(&mut self, url: Option<String>, address: &str, name: &str, notes: &str) -> bool {
        let Some(url) = url else { return false };
        let uid = beavermail_carddav::new_uid();
        let text = beavermail_carddav::vcard::new_card(&uid, name, &[address.to_owned()], notes);
        if let Err(e) = self.archive.add_card(&url, &beavermail_carddav::new_href(&url, &uid), &text, &beavermail_carddav::fields(&text)) {
            self.error = Some(format!("Could not add the contact to the address book: {e}"));
            return false;
        }
        self.address_book = None;
        self.sync_book(&url);
        self.notice = Some((format!("{} is in your address book", if name.trim().is_empty() { address } else { name.trim() }), std::time::Instant::now()));
        true
    }

    /// The address book contacts added here go to: the one shown in Contacts, else the default one;
    /// never a read-only one.
    fn default_book(&self) -> Option<String> {
        let mut writable = self.settings.address_books.iter().filter(|b| !b.read_only);
        let first = writable.clone().next();
        let shown = writable.clone().find(|b| self.contacts_shown.as_deref() == Some(b.url.as_str()));
        shown.or(writable.find(|b| b.default)).or(first).map(|b| b.url.clone())
    }

    /// The address book on a server "Add to address book" sends someone to: the default one, else the
    /// first that can be written.
    fn server_book(&self) -> Option<String> {
        let mut writable = self.settings.address_books.iter().filter(|b| !b.read_only && !b.is_local());
        let first = writable.clone().next();
        writable.find(|b| b.default).or(first).map(|b| b.url.clone())
    }

    /// Reads a file of contacts (vCard, or CSV by its name) and asks where to import them; those whose
    /// address an address book already has are left out, as are repeats in the file.
    fn read_contacts(&mut self, book: Option<String>, file: String, text: &str) {
        let cards = if file.to_lowercase().ends_with(".csv") {
            match beavermail_carddav::import::from_csv(text) {
                Ok(read) => read.iter().map(|c| beavermail_carddav::vcard::card_text(&beavermail_carddav::new_uid(), c)).collect(),
                Err(e) => {
                    self.error = Some(format!("{file} has no contacts BeaverMail can read: {e}"));
                    return;
                }
            }
        } else {
            beavermail_carddav::import::from_vcf(text, beavermail_carddav::new_uid)
        };
        if cards.is_empty() {
            self.error = Some(format!("{file} has no contacts BeaverMail can read: export them as vCard (.vcf) or CSV"));
            return;
        }
        let total = cards.len();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let cards: Vec<String> = cards
            .into_iter()
            .filter(|text| {
                let emails = beavermail_carddav::fields(text).emails;
                let known = emails.iter().any(|e| seen.contains(e) || self.archive.card_with_email(e).ok().flatten().is_some());
                seen.extend(emails);
                !known
            })
            .collect();
        let book = book.or_else(|| self.default_book()).unwrap_or_else(|| beavermail_core::AddressBook::LOCAL.to_owned());
        self.importing = Some(ImportContacts { file, book, skipped: total - cards.len(), cards });
    }

    /// "Import contacts": how many, into which address book.
    fn import_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(mut form) = self.importing.take() else { return };
        let books: Vec<(String, String)> = self.settings.address_books.iter().filter(|b| !b.read_only).map(|b| (b.url.clone(), books::label(b, &self.settings.address_books))).collect();
        let (mut import, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("import_contacts")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH);
            ui.heading("Import contacts");
            let found = match form.cards.len() {
                1 => "1 contact".to_owned(),
                n => format!("{n} contacts"),
            };
            let mut about = format!("{found} in {}.", form.file);
            if form.skipped > 0 {
                about.push_str(&format!(" {} already in your address books, or twice in the file, left out.", form.skipped));
            }
            ui.label(RichText::new(about).color(t.text_dim));
            ui.add_space(12.0);
            form_grid(ui, "import_contacts_form", |ui| {
                ui.label("Into");
                let shown = books.iter().find(|(url, _)| *url == form.book).map(|(_, name)| name.clone()).unwrap_or_default();
                egui::ComboBox::from_id_salt("import_book").width(FIELD_WIDTH).selected_text(shown).show_ui(ui, |ui| {
                    for (url, name) in &books {
                        ui.selectable_value(&mut form.book, url.clone(), name);
                    }
                });
                ui.end_row();
            });
            if form.book != beavermail_core::AddressBook::LOCAL {
                ui.label(RichText::new("Sent to the server, so every device that syncs this address book gets them.").size(13.0).color(t.text_dim));
            }
            ui.add_space(12.0);
            let ready = !form.cards.is_empty();
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                import = views::primary_button(ui, t, "Import", ready).on_disabled_hover_text("Every contact in the file is already in your address books").clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if import {
            let mut done = 0;
            for text in &form.cards {
                let uid = beavermail_carddav::vcard::parse(text).uid;
                if let Err(e) = self.archive.add_card(&form.book, &beavermail_carddav::new_href(&form.book, &uid), text, &beavermail_carddav::fields(text)) {
                    self.error = Some(format!("Could not import every contact ({done} of {} done): {e}", form.cards.len()));
                    break;
                }
                done += 1;
            }
            self.address_book = None;
            self.sync_book(&form.book);
            self.notice = Some((if done == 1 { "1 contact imported".to_owned() } else { format!("{done} contacts imported") }, std::time::Instant::now()));
        } else if !cancel && !modal.should_close() {
            self.importing = Some(form);
        }
    }

    /// "New contact": an address, and a name if wished; their card opens to be saved.
    fn new_contact_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let book = self.default_book();
        let Some((address, name)) = self.new_contact.as_mut() else { return };
        let valid = beavermail_smtp::valid_address(address);
        let (mut add, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("new_contact")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH);
            ui.heading("New contact");
            let about = match &book {
                Some(url) if url == beavermail_core::AddressBook::LOCAL => "Added to your contacts on this computer.".to_owned(),
                Some(url) => format!("Added to {}.", self.settings.address_books.iter().find(|b| b.url == *url).map(|b| if b.name.is_empty() { books::host(url).to_owned() } else { format!("{} on {}", b.name, books::host(url)) }).unwrap_or_default()),
                None => "Their card opens with what you type; save it there.".to_owned(),
            };
            ui.label(RichText::new(about).color(t.text_dim));
            ui.add_space(12.0);
            form_grid(ui, "new_contact_form", |ui| {
                ui.label("Email");
                let email = ui.add(field(address).hint_text("name@example.com"));
                // On opening only: once the user is in a field, it is theirs.
                if ui.memory(|m| m.focused().is_none()) {
                    email.request_focus();
                }
                ui.end_row();
                ui.label("Name");
                ui.add(field(name).hint_text("Optional"));
                ui.end_row();
            });
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                add = views::primary_button(ui, t, if book.is_some() { "Add contact" } else { "Open their card" }, valid).on_disabled_hover_text("Type an email address first").clicked() || (valid && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                cancel = ui.button("Cancel").clicked();
            });
        });
        if add && let Some((address, name)) = self.new_contact.take() {
            let address = address.trim().to_lowercase();
            // Someone the address book already has opens as they are: never a second card.
            if self.archive.card_with_email(&address).ok().flatten().is_none() {
                self.add_to_book(book, &address, name.trim(), "");
            }
            self.contact_pane = self.load_card(&address, &name);
        } else if cancel || modal.should_close() {
            self.new_contact = None;
        }
    }

    /// New folder: its account (when there are several), the folder it goes inside, and its name.
    fn new_folder_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(mut form) = self.new_folder.take() else { return };
        let accounts: Vec<(u64, String)> = self.accounts.iter().filter(|v| v.source.is_some()).map(|v| (v.serial, v.account.address().to_owned())).chain(self.here.is_some().then(|| (LOCAL_SERIAL, "On this computer".to_owned()))).collect();
        let folders: Vec<(String, Role)> = self
            .view(form.serial)
            .map(|v| views::folder_tree(&v.mailboxes).into_iter().map(|(i, _)| &v.mailboxes[i]).filter(|m| !v.in_trash_or_spam(&m.name)).map(|m| (m.name.clone(), m.role)).collect())
            .unwrap_or_default();
        let delimiter = self.view(form.serial).and_then(AccountView::delimiter);
        let shown = |name: &str, role: Role| views::folder_path(name, role, delimiter);
        let (mut create, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("new_folder")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH);
            ui.heading(if form.renaming.is_some() { "Rename folder" } else { "New folder" });
            let about = match (form.serial == LOCAL_SERIAL, form.renaming.is_some()) {
                (true, _) => "Kept on this computer only, apart from every account's server.",
                (false, true) => "Renamed on the server, with the folders inside it, so every device sees the new name.",
                (false, false) => "Made on the server, so every device that reads this account sees it.",
            };
            ui.label(RichText::new(about).color(t.text_dim));
            ui.add_space(12.0);
            form_grid(ui, "new_folder_form", |ui| {
                if accounts.len() > 1 && form.renaming.is_none() {
                    ui.label("Where");
                    let current = accounts.iter().find(|(s, _)| *s == form.serial).map(|(_, a)| a.clone()).unwrap_or_default();
                    egui::ComboBox::from_id_salt("new_folder_account").width(FIELD_WIDTH).selected_text(current).show_ui(ui, |ui| {
                        for (serial, address) in &accounts {
                            if ui.selectable_label(form.serial == *serial, address).clicked() && form.serial != *serial {
                                (form.serial, form.parent) = (*serial, None);
                            }
                        }
                    });
                    ui.end_row();
                }
                if form.renaming.is_none() {
                    ui.label("Inside");
                    let inside = form.parent.as_deref().map_or("Top level".to_owned(), |p| shown(p, folders.iter().find(|(n, _)| n == p).map_or(Role::Other, |(_, r)| *r)));
                    egui::ComboBox::from_id_salt("new_folder_parent").width(FIELD_WIDTH).selected_text(inside).show_ui(ui, |ui| {
                        if ui.selectable_label(form.parent.is_none(), "Top level").clicked() {
                            form.parent = None;
                        }
                        for (name, role) in &folders {
                            if ui.selectable_label(form.parent.as_deref() == Some(name.as_str()), shown(name, *role)).clicked() {
                                form.parent = Some(name.clone());
                            }
                        }
                    });
                    ui.end_row();
                }
                ui.label("Name");
                let field = ui.add_enabled(!form.busy, field(&mut form.name).hint_text("Receipts"));
                // On opening only: once the user is in a field, it is theirs.
                if ui.memory(|m| m.focused().is_none()) {
                    field.request_focus();
                }
                if field.changed() {
                    form.error = None;
                }
                ui.end_row();
            });
            if let Some(error) = &form.error {
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(error).color(t.danger)).wrap());
            }
            ui.add_space(12.0);
            let ready = !form.busy && !form.name.trim().is_empty();
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                let label = match (form.busy, form.renaming.is_some()) {
                    (true, true) => "Renaming…",
                    (true, false) => "Creating…",
                    (false, true) => "Rename",
                    (false, false) => "Create folder",
                };
                create = views::primary_button(ui, t, label, ready).on_disabled_hover_text("Type a name first").clicked() || (ready && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                cancel = ui.button("Cancel").clicked();
                if form.busy {
                    ui.add(egui::Spinner::new().size(16.0));
                }
            });
        });
        if create && let Some(source) = self.view(form.serial).and_then(|v| v.source.clone()) {
            (form.busy, form.error) = (true, None);
            let (serial, parent, name) = (form.serial, form.parent.clone(), form.name.clone());
            match form.renaming.clone() {
                Some(from) => self.spawn(async move { Event::FolderRenamed(serial, from.clone(), source.rename_folder(&from, &name).await) }),
                None => self.spawn(async move { Event::FolderMade(serial, source.create_folder(parent.as_deref(), &name).await) }),
            }
        }
        if !(cancel || modal.should_close()) {
            self.new_folder = Some(form);
        }
    }

    /// Asks account `serial`'s server for its folders again, after one was made, renamed or deleted.
    fn refresh_folders(&mut self, serial: u64) {
        if let Some(source) = self.view(serial).and_then(|v| v.source.clone()) {
            self.spawn(async move { Event::Mailboxes(serial, source.mailboxes().await, true) });
        }
    }

    /// Folder `from` of account `serial` is called `to` now, and those inside it with it: the names this
    /// app keeps follow at once (the folder shown, which folders are folded, their order, moves waiting offline), so
    /// the list read again finds them.
    fn folder_renamed(&mut self, serial: u64, from: &str, to: &str) {
        let Some(view) = self.view_mut(serial) else { return };
        let (key, delimiter) = (view.account.key().to_owned(), view.delimiter());
        let renamed = |name: &str| match name.strip_prefix(from) {
            Some("") => Some(to.to_owned()),
            Some(rest) if views::is_inside(name, from, delimiter) => Some(format!("{to}{rest}")),
            _ => None,
        };
        for mailbox in &mut view.mailboxes {
            if let Some(new) = renamed(&mailbox.name) {
                mailbox.name = new;
            }
        }
        let prefix = folder_open_key(&key, "");
        self.settings.folded = std::mem::take(&mut self.settings.folded)
            .into_iter()
            .map(|k| match k.strip_prefix(&prefix).and_then(renamed) {
                Some(new) => folder_open_key(&key, &new),
                None => k,
            })
            .collect();
        let prefix = Settings::sort_key(&key, "");
        self.settings.sorts = std::mem::take(&mut self.settings.sorts)
            .into_iter()
            .map(|(k, sort)| match k.strip_prefix(&prefix).and_then(renamed) {
                Some(new) => (Settings::sort_key(&key, &new), sort),
                None => (k, sort),
            })
            .collect();
        self.save_settings();
        for change in self.offline_changes.iter_mut().filter(|c| c.0 == serial) {
            if let Action::Move(folder) = &mut change.3
                && let Some(new) = renamed(folder)
            {
                *folder = new;
            }
        }
        self.save_offline();
        self.refresh_folders(serial);
    }

    /// Confirms deleting a folder. It goes into the trash, with the folders inside it and their messages,
    /// to be brought back from there; one in the trash already, or one the server refused there, is deleted
    /// for good.
    fn folder_delete_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some((serial, name, refused)) = self.confirm_folder_delete.clone() else { return };
        let Some(view) = self.view(serial) else {
            self.confirm_folder_delete = None;
            return;
        };
        let delimiter = view.delimiter();
        let inside: Vec<&Mailbox> = view.mailboxes.iter().filter(|m| views::is_inside(&m.name, &name, delimiter)).collect();
        let messages: u32 = view.mailboxes.iter().filter(|m| m.name == name).chain(inside.iter().copied()).map(|m| m.total).sum();
        let title = views::folder_path(&name, Role::Other, delimiter);
        let in_trash = view.mailboxes.iter().any(|m| m.role == Role::Trash && views::is_inside(&name, &m.name, delimiter));
        let on_computer = serial == LOCAL_SERIAL;
        let for_good = in_trash || refused.is_some();
        let (mut confirm, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("confirm_folder_delete")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.8);
            ui.heading(if for_good { format!("Delete {title} for good?") } else { format!("Move {title} to Trash?") });
            let folders = match inside.len() {
                0 => String::new(),
                n => format!(", with the {n} folder{} inside it,", if n == 1 { "" } else { "s" }),
            };
            let count = format!("{} message{}", views::thousands(messages), if messages == 1 { "" } else { "s" });
            let what = match &refused {
                Some(why) => format!("The server did not take it into the trash ({why}). The folder{folders} and its {count} can only be deleted from the server, and cannot be recovered."),
                None if for_good && on_computer => format!("The folder{folders} and its {count} will be deleted from this computer and cannot be recovered."),
                None if for_good => format!("The folder{folders} and its {count} will be deleted from the server and cannot be recovered."),
                None => format!("The folder{folders} and its {count} go into Trash, where they can be brought back from."),
            };
            ui.add(egui::Label::new(RichText::new(what).color(t.text_dim)).wrap());
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                confirm = if for_good {
                    ui.add(egui::Button::new(RichText::new("Delete for good").color(t.on_accent)).fill(t.danger)).clicked()
                } else {
                    views::primary_button(ui, t, "Move to Trash", true).clicked()
                };
                cancel = ui.button("Cancel").clicked();
            });
        });
        if confirm && let Some(source) = self.view(serial).and_then(|v| v.source.clone()) {
            match for_good {
                true => self.spawn(async move { Event::FolderDeleted(serial, name.clone(), source.delete_folder(&name).await) }),
                false => self.spawn(async move { Event::FolderTrashed(serial, name.clone(), source.trash_folder(&name).await) }),
            }
        }
        if confirm || cancel || modal.should_close() {
            self.confirm_folder_delete = None;
        }
    }

    /// Syncs the address book at `url` now, to send a change made here.
    fn sync_book(&mut self, url: &str) {
        self.sync_contacts(Some(url));
    }

    /// Confirms deleting an address-book card: it goes from the server, so from every device that syncs it.
    fn card_delete_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(id) = self.confirm_card_delete else { return };
        let Some(stored) = self.archive.card(id).ok().flatten() else {
            self.confirm_card_delete = None;
            return;
        };
        let who = if stored.name.is_empty() { stored.emails.first().or(stored.phones.first()).cloned().unwrap_or_default() } else { stored.name.clone() };
        let (mut confirm, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("confirm_card_delete")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.85);
            let local = stored.book == beavermail_core::AddressBook::LOCAL;
            ui.heading(if local { format!("Delete {who}?") } else { format!("Delete {who} everywhere?") });
            let about = if local { "They are deleted from your contacts on this computer." } else { "They are deleted from your address book on the server, and from every device that syncs it." };
            ui.label(RichText::new(about).color(t.text_dim));
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                confirm = ui.add(egui::Button::new(RichText::new(if local { "Delete" } else { "Delete everywhere" }).color(t.on_accent)).fill(t.danger)).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if confirm {
            match self.archive.delete_card(id) {
                Ok(()) => {
                    // Not left behind as a contact of this computer either.
                    for email in &stored.emails {
                        let _ = self.archive.unsave_contact(email);
                    }
                    if self.contact_pane.as_ref().is_some_and(|c| c.book_card == Some(id)) {
                        self.contact_pane = None;
                    }
                    if self.card.as_ref().is_some_and(|c| c.book_card == Some(id)) {
                        self.card = None;
                    }
                    self.address_book = None;
                    self.sync_book(&stored.book);
                }
                Err(e) => self.error = Some(format!("Could not delete the contact: {e}")),
            }
        }
        if confirm || cancel || modal.should_close() {
            self.confirm_card_delete = None;
        }
    }

    /// Confirms removing an account: what was downloaded and the saved password go with it.
    fn remove_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let Some(serial) = self.confirm_remove else { return };
        let Some(name) = self.view(serial).map(|v| v.account.address().to_owned()) else {
            self.confirm_remove = None;
            return;
        };
        let (mut confirm, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("confirm_remove")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.8);
            ui.heading(format!("Remove {name}?"));
            ui.label(RichText::new("The mail downloaded to this computer and the saved password are deleted. Nothing changes on the server, so the account can be added again.").color(t.text_dim));
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                confirm = ui.add(egui::Button::new(RichText::new("Remove account").color(t.on_accent)).fill(t.danger)).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if confirm {
            self.remove_account(serial);
        }
        if confirm || cancel || modal.should_close() {
            self.confirm_remove = None;
        }
    }

    /// Role of the folder being shown.
    fn role(&self) -> Role {
        if self.unified {
            return self.unified_role;
        }
        let (serial, index) = self.selected.unzip();
        serial.zip(index).and_then(|(s, i)| self.view(s)?.mailboxes.get(i)).map_or(Role::Other, |m| m.role)
    }

    /// Runs a user action; trashing from the trash asks first, because that erases for good.
    fn request(&mut self, id: MessageId, action: Action) {
        // A new command: what waited for Undo goes to the server now.
        self.send_pending();
        let whole = self.conversation(id);
        if matches!(action, Action::Reply | Action::ReplyAll | Action::Forward) {
            self.answer(id, action);
        } else if whole.len() > 1 {
            // Triage goes on with the conversation that takes this one's row, as for a single message.
            let row = self.listed().iter().position(|i| self.conversations.same(*i, id));
            let open = self.message.is_some_and(|m| whole.contains(&m));
            self.request_all(whole, action.clone());
            if action.removes() && open && self.confirm_erase.is_empty()
                && let Some(next) = row.and_then(|r| self.listed().get(r).copied())
            {
                self.move_to(next);
            }
        } else if matches!(action, Action::Trash) && self.erases(id) {
            self.confirm_erase = vec![id];
        } else {
            self.act(id, action);
        }
    }

    /// Whether moving message `id` to the trash erases it, after asking: it is in Trash already.
    fn erases(&self, id: MessageId) -> bool {
        self.role_of(id) == Role::Trash
    }

    /// The messages a command applies to: those picked in the list, or else the one open.
    fn targets(&self) -> Vec<MessageId> {
        if let Some(ids) = &self.menu_targets {
            return ids.clone();
        }
        if self.picked.len() >= 2 { self.picked.clone() } else { self.message.into_iter().collect() }
    }

    /// Runs `command` on `ids`, from a right-click menu, leaving the open message as it is.
    fn run_on(&mut self, ids: Vec<MessageId>, command: Command) {
        self.menu_targets = Some(ids);
        if self.can(command).is_ok() {
            self.run(command);
        }
        self.menu_targets = None;
    }

    /// The right-click menu of messages `ids` in the list: the commands that act on them, with their keys,
    /// those that cannot dimmed with the reason. Returns the one chosen.
    fn message_menu(&self, ui: &mut egui::Ui, ids: &[MessageId]) -> Option<Command> {
        let ctx = ui.ctx().clone();
        let mut chosen = None;
        let many = ids.len() >= 2;
        let all = |test: fn(&MessageSummary) -> bool| ids.iter().all(|id| self.summary_of(*id).is_some_and(test));
        let mut item = |ui: &mut egui::Ui, command: Command, label: &str| {
            let able = self.can_on(command, ids.to_vec());
            let button = egui::Button::new(label).shortcut_text(command.keys(&ctx));
            let response = ui.add_enabled(able.is_ok(), button);
            let response = match able {
                Err(why) => response.on_disabled_hover_text(why),
                Ok(()) => response,
            };
            if response.clicked() {
                chosen = Some(command);
                ui.close();
            }
        };
        if !many {
            item(ui, Command::OpenInTab, "Open in a tab");
            if self.searching() || self.unified {
                item(ui, Command::OpenInFolder, "Open in its folder");
            }
            ui.separator();
            for command in [Command::Reply, Command::ReplyAll, Command::Forward] {
                item(ui, command, command.label());
            }
            ui.separator();
            item(ui, Command::MakeTask, "Make a task…");
        }
        item(ui, Command::ToggleRead, if ids.iter().any(|id| self.summary_of(*id).is_some_and(|m| m.unread)) { "Mark as read" } else { "Mark as unread" });
        item(ui, Command::Pin, if all(|m| m.pinned) { "Unpin" } else { "Pin" });
        item(ui, Command::Star, if all(|m| m.starred) { "Unstar" } else { "Star" });
        ui.menu_button("Label", |ui| {
            for (n, (keyword, name, _)) in theme::labels().into_iter().enumerate().take(usize::from(u8::MAX)) {
                let has = ids.iter().all(|id| self.summary_of(*id).is_some_and(|m| m.labels.contains(&keyword)));
                item(ui, Command::Label(n as u8 + 1), &if has { format!("Remove {name}") } else { name });
            }
            ui.separator();
            item(ui, Command::ClearLabels, "Remove all labels");
        });
        ui.separator();
        for command in [Command::MoveTo, Command::Archive, Command::Trash] {
            item(ui, command, command.label());
        }
        // Back to the Inbox where that is what makes sense, Spam elsewhere.
        if self.can_on(Command::NotSpam, ids.to_vec()).is_ok() {
            item(ui, Command::NotSpam, "Not spam");
        } else {
            item(ui, Command::Spam, "Spam");
        }
        if !many {
            ui.separator();
            item(ui, Command::TrustSender, "Trust sender");
            item(ui, Command::BlockSender, "Block sender…");
            item(ui, Command::CreateFilter, "Create filter…");
            item(ui, Command::ViewSource, "View source");
        }
        chosen
    }

    /// Shows the folder message `id` is in, with the message open there: from a search result or All inboxes.
    fn open_in_folder(&mut self, id: MessageId) {
        let Some(serial) = self.serial_of(id) else { return };
        let folder = match self.hits.iter().find(|(_, h)| h.message.id == id).filter(|_| self.searching()) {
            Some((_, hit)) => Some(hit.folder.clone()),
            None => self.view(serial).and_then(|v| v.mailboxes.iter().find(|m| m.role == self.unified_role)).map(|m| m.name.clone()),
        };
        let Some(index) = folder.and_then(|f| self.view(serial)?.mailboxes.iter().position(|m| m.name == f)) else { return };
        self.query.clear();
        self.hits.clear();
        self.show_suspicious = false;
        self.select_mailbox(serial, index);
        self.list_to_end = false;
        self.open_when_listed = Some(id);
    }

    /// Moves `ids` to folder `index` of account `serial`. To the archive, the trash or Spam it is the
    /// command of that name, so Spam learns from it too.
    fn move_to_folder(&mut self, ids: Vec<MessageId>, serial: u64, index: usize) {
        let (ids, across): (Vec<MessageId>, Vec<MessageId>) = ids.into_iter().partition(|id| self.serial_of(*id) == Some(serial));
        if !across.is_empty() {
            self.move_across(across, serial, index);
        }
        if ids.is_empty() {
            return;
        }
        let Some(mailbox) = self.view(serial).and_then(|v| v.mailboxes.get(index)) else { return };
        let from_spam = ids.first().is_some_and(|id| self.role_of(*id) == Role::Junk);
        let action = match mailbox.role {
            Role::Archive => Action::Archive,
            Role::Trash => Action::Trash,
            Role::Junk => Action::Spam,
            Role::Inbox if from_spam => Action::NotSpam,
            _ => Action::Move(mailbox.name.clone()),
        };
        self.request_all(ids, action);
    }

    /// Moves messages into folder `index` of another account or of this computer: each is read whole
    /// where it is (from here when stored), put there, and only then taken away, deleted for good where
    /// it can be deleted alone (this computer, a server with UIDPLUS), else into its Trash.
    fn move_across(&mut self, ids: Vec<MessageId>, to: u64, index: usize) {
        let Some(view) = self.view(to) else { return };
        let (Some(target), Some(folder)) = (view.source.clone(), view.mailboxes.get(index).map(|m| m.name.clone())) else { return };
        let mut ids: Vec<MessageId> = ids.into_iter().flat_map(|id| self.conversation(id)).collect();
        let mut seen = std::collections::HashSet::new();
        ids.retain(|id| seen.insert(*id));
        for id in ids {
            let (Some(from), Some(summary)) = (self.serial_of(id), self.summary_of(id)) else { continue };
            let Some(source) = self.view(from).filter(|_| from != to).and_then(|v| v.source.clone()) else { continue };
            let flags = beavermail_store::Flags { unread: summary.unread, pinned: summary.pinned, starred: summary.starred, labels: summary.labels.join(" ") };
            let (target, folder) = (target.clone(), folder.clone());
            self.moving_across += 1;
            self.spawn(async move {
                let put = match source.source(id).await {
                    Ok(raw) => target.add(&folder, &raw, &flags).await,
                    Err(e) => Err(e),
                };
                let result = match put {
                    Err(e) => Err((e, false)),
                    Ok(()) if source.is_local() || source.purges() => source.purge(id).await.map_err(|e| (e, true)),
                    Ok(()) => source.trash(id).await.map_err(|e| (e, true)),
                };
                Event::MovedAcross(from, (to, index), id, result)
            });
        }
    }

    /// Runs `action` on several messages at once, as [`Self::request`] does on one. Spam and Not spam
    /// mark the senders and keep the messages as examples, as one at a time.
    fn request_all(&mut self, ids: Vec<MessageId>, action: Action) {
        self.send_pending();
        let mut ids: Vec<MessageId> = ids.into_iter().flat_map(|id| self.conversation(id)).collect();
        let mut seen = std::collections::HashSet::new();
        ids.retain(|id| seen.insert(*id));
        let Some(&first) = ids.first() else { return };
        if ids.len() == 1 && !matches!(action, Action::Spam | Action::NotSpam) {
            return self.request(first, action);
        }
        if matches!(action, Action::Trash) && self.erases(first) {
            self.confirm_erase = ids;
            return;
        }
        // The reader is left empty rather than walking through messages about to go.
        if action.removes() && self.message.is_some_and(|id| ids.contains(&id)) {
            self.message = None;
            self.body = None;
            self.in_tab = false;
        }
        match action {
            Action::Spam => self.move_to_spam(&ids),
            Action::NotSpam => ids.iter().for_each(|id| self.not_spam(*id)),
            _ => ids.iter().for_each(|id| self.act(*id, action.clone())),
        }
        // Marking read keeps the selection, as the messages are still there.
        if action.removes() {
            self.picked.clear();
        }
    }

    /// Ctrl+click: adds message `id` to the picked ones, or takes it out. The open message is the
    /// first picked, as a list shows it selected.
    fn toggle_pick(&mut self, id: MessageId) {
        if self.picked.is_empty()
            && let Some(open) = self.listed_open(&self.listed()).filter(|open| *open != id)
        {
            self.picked.push(open);
        }
        match self.picked.iter().position(|p| *p == id) {
            Some(at) => {
                self.picked.remove(at);
            }
            None => self.picked.push(id),
        }
        if let [only] = self.picked[..] {
            self.move_to(only);
        }
    }

    /// The row of `ids` showing the open message: in conversations, the row of its conversation.
    fn listed_open(&self, ids: &[MessageId]) -> Option<MessageId> {
        let open = self.message?;
        ids.iter().copied().find(|i| *i == open).or_else(|| ids.iter().copied().find(|i| self.threaded() && self.conversations.same(*i, open)))
    }

    /// Shift+click: picks every message from the first picked (or the open one) to `id`, in list order.
    fn pick_range(&mut self, id: MessageId) {
        let ids = self.listed();
        let Some(anchor) = self.picked.first().copied().or_else(|| self.listed_open(&ids)) else { return self.move_to(id) };
        if let Some(range) = range(&ids, anchor, id) {
            self.picked = range;
        }
    }

    /// Opens a reply or a forward of the open message.
    /// Opens a reply or a forward of message `id` with its text: the open message's, else read in the
    /// background (from this computer when stored), without opening the message.
    fn answer(&mut self, id: MessageId, action: Action) {
        if self.message == Some(id)
            && let (Some(tab), Some(open)) = (self.open_tab(), &self.body)
        {
            let (serial, body) = (tab.serial, open.data.clone());
            return self.answer_with(serial, id, action, &body);
        }
        let Some(serial) = self.serial_of(id) else { return };
        let Some(source) = self.view(serial).and_then(|v| v.source.clone()) else {
            self.error = Some("Its account is not connected. Check its password in Settings.".into());
            return;
        };
        self.spawn(async move { Event::Answer(serial, id, action, source.body(id).await.map(Box::new)) });
    }

    /// Opens the compose window for a reply or a forward of message `id`, whose text is `body`.
    fn answer_with(&mut self, serial: u64, id: MessageId, action: Action, body: &MessageBody) {
        let Some(summary) = self.summary_of(id) else { return };
        // The message's own folder gives the attachments; the account it came to sends the answer. Kept
        // on this computer, that is the account it was written to, else the first one that sends.
        let source = self.view(serial).and_then(|v| v.source.clone());
        let senders = self.senders();
        let written_to = |(s, address): &&(u64, String)| {
            body.to.iter().chain(&body.cc).any(|r| r.to_lowercase().contains(&address.to_lowercase())) || self.view(*s).is_some_and(|v| compose::written_to_alias(&v.account.aliases, body).is_some())
        };
        let from = if senders.iter().any(|(s, _)| *s == serial) { Some(serial) } else { senders.iter().find(written_to).or(senders.first()).map(|(s, _)| *s) };
        let Some(view) = from.and_then(|f| self.view(f)) else { return };
        // Written to one of the account's aliases: the answer goes from that address.
        let alias = compose::written_to_alias(&view.account.aliases, body).unwrap_or_default();
        let own = if alias.is_empty() { view.account.address() } else { alias.as_str() };
        let key = view.account.key();
        let compose = match action {
            Action::Forward => compose::Compose::forward(view.serial, &key, summary, body, &body.files().cloned().collect::<Vec<_>>()),
            _ => compose::Compose::reply(view.serial, own, summary, body, matches!(action, Action::ReplyAll)),
        };
        let mut compose = compose.with_signature(view.account.signature_for(&alias));
        compose.sig_alias = alias.clone();
        compose.alias = alias;
        if !matches!(action, Action::Forward) {
            compose.answers = Some(id);
        }
        let carry = std::mem::take(&mut compose.carry);
        let draft = compose.id.clone();
        if self.compose.is_none() {
            self.start_compose(Some(compose));
            // The attachments of a forwarded message are copied in the background.
            if let Some(source) = source {
                for (index, slot) in carry {
                    let (vault, draft, source) = (self.vault.clone(), draft.clone(), source.clone());
                    self.spawn(async move {
                        let result = match source_attachment(&source, id, index).await {
                            Ok((_, bytes)) => vault.write(&slot, &bytes).map_err(|e| e.to_string()),
                            Err(e) => Err(e.to_string()),
                        };
                        Event::FileStored(draft, slot, result)
                    });
                }
            }
        }
    }

    /// Copies files into the open draft's folder in the vault, in the background.
    fn attach_files(&mut self, paths: Vec<std::path::PathBuf>) {
        let Some(compose) = self.compose.as_mut() else { return };
        let (key, draft) = (compose.key.clone(), compose.id.clone());
        for (source, slot) in compose.add_pending(&key, compose::usable(paths)) {
            let (vault, tx, ctx, draft) = (self.vault.clone(), self.tx.clone(), self.ctx.clone(), draft.clone());
            // Reading a big file must not hold up the window.
            self.runtime.spawn_blocking(move || {
                let result = std::fs::read(&source).map_err(|e| format!("{}: {e}", source.display())).and_then(|bytes| vault.write(&slot, &bytes).map_err(|e| e.to_string()));
                let _ = tx.send(Event::FileStored(draft, slot, result));
                ctx.request_repaint();
            });
        }
    }

    /// Saves the draft of a compose window (or removes it when nothing is written any more).
    fn save_draft(&mut self, compose: &mut compose::Compose) {
        if compose.is_empty() {
            self.delete_draft(compose);
        } else {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            match drafts::save(&self.vault, &compose.key, &compose.to_draft(now)) {
                Ok(()) => compose.mark_saved(),
                Err(e) => self.error = Some(format!("Could not save the draft: {e}")),
            }
        }
        self.read_drafts();
    }

    fn delete_draft(&mut self, compose: &compose::Compose) {
        if let Err(e) = self.forget_draft(compose.from, &compose.key, &compose.id, compose.may_be_on_server()) {
            self.error = Some(format!("Could not delete the draft: {e}"));
        }
    }

    /// Deletes draft `id` of account `serial` (whose key is `key`): on this computer, in the server's
    /// Drafts folder when a copy may be there, and from the lists at once, since the server's copy
    /// would otherwise show in Drafts until the next sync.
    fn forget_draft(&mut self, serial: u64, key: &str, id: &str, on_server: bool) -> Result<(), MailError> {
        let result = drafts::delete(&self.vault, key, id);
        if on_server {
            self.delete_on_server(serial, key, id);
        }
        let copy = beavermail_smtp::draft_message_id(id);
        self.messages.retain(|m| m.message_id != copy);
        self.read_drafts();
        result
    }

    /// Removes the copy of draft `id` from account `serial`'s server (whose key is `key`). Until the
    /// server confirms, the id is kept, so a delete that fails (offline, an error) is made at the next
    /// connection rather than leave the copy there for good.
    fn delete_on_server(&mut self, serial: u64, key: &str, id: &str) {
        if let Err(e) = drafts::set_deleted(&self.vault, key, id, true) {
            self.error = Some(format!("Could not delete the draft: {e}"));
        }
        if let Some(source) = self.view(serial).and_then(|v| v.source.clone()) {
            let gone = id.to_owned();
            self.spawn(async move { Event::DraftPushed(serial, gone.clone(), 0, source.delete_draft(&gone).await) });
        }
    }

    /// Stores a copy of the draft in the account's Drafts folder, so other devices see it. The files are
    /// read from the vault and the message is built off the window's thread.
    fn push_draft(&mut self, compose: &mut compose::Compose) {
        compose.pushing = self.upload_draft(compose);
    }

    /// Builds and stores the copy of `compose`'s draft on the server; false when it has no server.
    fn upload_draft(&mut self, compose: &compose::Compose) -> bool {
        let Some(view) = self.view(compose.from) else { return false };
        let Some(source) = view.source.clone() else { return false };
        let message = compose.outgoing(&view.account.sender_as(&compose.alias), self.settings.rich_outgoing);
        // A message meant to go encrypted is not left readable on the server as a draft: it is
        // encrypted to the user's own key.
        let address = view.account.address().to_owned();
        let to_self = if compose.encrypt { self.seal_to_self(&address) } else { None };
        let (files, vault, id, snapshot, serial) = (compose.file_list(), self.vault.clone(), compose.id.clone(), compose.snapshot(), compose.from);
        self.spawn(async move {
            let built = tokio::task::spawn_blocking({
                let (id, mut message) = (id.clone(), message);
                move || -> Result<Vec<u8>, String> {
                    message.attachments = attachments::read_files(&vault, &files)?;
                    let raw = render_draft(&message, &id).map_err(|e| e.to_string())?;
                    match &to_self {
                        Some(seal) => beavermail_crypto::seal(&raw, seal),
                        None => Ok(raw),
                    }
                }
            })
            .await;
            let result = match built {
                Ok(Ok(raw)) => source.save_draft(&id, raw).await,
                Ok(Err(e)) => Err(MailError::Backend(e)),
                Err(e) => Err(MailError::Backend(e.to_string())),
            };
            Event::DraftPushed(serial, id, snapshot, result)
        });
        true
    }

    /// Asks account `serial`'s server which drafts its Drafts folder has a copy of, to upload the others.
    fn check_saved_drafts(&mut self, serial: u64) {
        let Some(source) = self.view(serial).and_then(|v| v.source.clone()) else { return };
        self.spawn(async move { Event::SavedDrafts(serial, source.saved_drafts().await) });
    }

    /// Brings account `serial`'s drafts here in line with its server, whose Drafts folder has a copy of
    /// those in `saved` (see [`drafts::reconcile`]); and removes the copies of drafts deleted here that
    /// are still there. Those queued to send and the one being written are left alone.
    /// The server answers one request at a time, so `saved` is never older than a copy stored before.
    fn reconcile_drafts(&mut self, serial: u64, saved: &[String]) {
        let Some(key) = self.view(serial).map(|v| v.account.key()) else { return };
        for id in drafts::deleted(&self.vault, &key) {
            match saved.contains(&id) {
                true => self.delete_on_server(serial, &key, &id),
                false => {
                    let _ = drafts::set_deleted(&self.vault, &key, &id, false);
                }
            }
        }
        let open = self.compose.as_ref().map(|c| c.id.clone());
        let ours: Vec<drafts::DraftData> = self.drafts.iter().filter(|(s, d)| *s == serial && open.as_ref() != Some(&d.id)).map(|(_, d)| d.clone()).collect();
        for draft in ours {
            match drafts::reconcile(&draft, saved.contains(&draft.id)) {
                drafts::Reconcile::Keep => {}
                drafts::Reconcile::Forget => {
                    if let Err(e) = drafts::delete(&self.vault, &key, &draft.id) {
                        self.error = Some(format!("Could not remove a draft sent or deleted elsewhere: {e}"));
                    }
                }
                drafts::Reconcile::Upload => {
                    let mut compose = compose::Compose::from_draft(serial, draft);
                    compose.key = key.clone();
                    // Encrypted to the user when it would go encrypted, as from the compose window.
                    if compose.encrypt_auto {
                        compose.encrypt = self.seal_keys(&compose).is_ok();
                    }
                    self.upload_draft(&compose);
                }
            }
        }
        self.read_drafts();
    }

    /// The draft on this computer that message `id` of a server's Drafts folder is a copy of.
    fn draft_of(&self, id: MessageId) -> Option<(u64, drafts::DraftData)> {
        let message_id = &self.messages.iter().find(|m| m.id == id)?.message_id;
        self.drafts.iter().chain(&self.outbox).chain(&self.scheduled).find(|(_, d)| beavermail_smtp::draft_message_id(&d.id) == *message_id).cloned()
    }

    /// Up/Down move through the list, E archives, Delete trashes, U toggles unread.
    fn handle_keys(&mut self, ctx: &egui::Context) {
        if self.form.is_some() || !self.confirm_erase.is_empty() || self.confirm_spam || !self.confirm_empty.is_empty() || self.confirm_remove.is_some() || self.confirm_unsubscribe.is_some() || self.confirm_block.is_some() || self.compose.is_some() || self.show_settings || self.palette.is_some() || self.locked() {
            return;
        }
        // Ctrl+N and Ctrl+K work while the search box has the keyboard; the other keys do not.
        let typing = ctx.egui_wants_keyboard_input();
        if let Some(command) = Command::ALL.into_iter().find(|c| c.pressed(ctx, typing)) {
            if self.can(command).is_ok() {
                self.run(command);
            }
            return;
        }
        if typing || self.section != Section::Mail {
            return;
        }
        let key = |k| ctx.input(|i| i.key_pressed(k));
        // In a message tab the list is not on screen: no moving through it.
        let ids: Vec<MessageId> = if self.in_tab { Vec::new() } else { self.listed() };
        let pos = self.message.and_then(|id| ids.iter().position(|i| self.conversations.same(*i, id) && (self.threaded() || *i == id)));
        let reading = self.in_tab || self.pane == Some(Pane::Reader);
        if key(egui::Key::Escape) {
            self.picked.clear();
            if reading && !self.in_tab {
                self.pane = Some(Pane::List);
            }
        }
        let shift = ctx.input(|i| i.modifiers.shift);
        if reading {
            let scroll = match () {
                _ if key(egui::Key::ArrowDown) => Some(Scroll::Lines(1.0)),
                _ if key(egui::Key::ArrowUp) => Some(Scroll::Lines(-1.0)),
                _ if key(egui::Key::PageDown) || (key(egui::Key::Space) && !shift) => Some(Scroll::Pages(1.0)),
                _ if key(egui::Key::PageUp) || (key(egui::Key::Space) && shift) => Some(Scroll::Pages(-1.0)),
                _ if key(egui::Key::Home) => Some(Scroll::Edge(false)),
                _ if key(egui::Key::End) => Some(Scroll::Edge(true)),
                _ => None,
            };
            self.reader_scroll = scroll.or(self.reader_scroll);
        } else if !ids.is_empty() {
            let page = (self.list_view.1 / self.list_row_h()).floor().max(1.0) as isize;
            let last = ids.len() - 1;
            // With Shift the open message stays the anchor and the far end of the picked range moves.
            let anchor = if shift { self.picked.first().copied().or_else(|| self.listed_open(&ids)) } else { None };
            let at = |id: MessageId| ids.iter().position(|i| *i == id);
            let from = match anchor.and_then(at) {
                Some(a) => self.picked.iter().filter_map(|p| at(*p)).max_by_key(|p| p.abs_diff(a)).or(Some(a)),
                None => pos,
            };
            let next = match () {
                _ if key(egui::Key::ArrowDown) => Some(from.map_or(0, |p| p.saturating_add(1))),
                _ if key(egui::Key::ArrowUp) => Some(from.map_or(0, |p| p.saturating_sub(1))),
                _ if key(egui::Key::PageDown) => Some(from.map_or(0, |p| p.saturating_add_signed(page))),
                _ if key(egui::Key::PageUp) => Some(from.map_or(0, |p| p.saturating_add_signed(-page))),
                _ if key(egui::Key::Home) => Some(0),
                _ if key(egui::Key::End) => Some(last),
                _ => None,
            };
            if let Some(next) = next.map(|n| n.min(last)) {
                self.list_reveal = Some(next);
                if let Some(range) = anchor.and_then(|a| range(&ids, a, ids[next])) {
                    self.picked = if range.len() >= 2 { range } else { Vec::new() };
                } else if pos != Some(next) {
                    self.move_to(ids[next]);
                }
            }
        }
    }

    /// Whether `command` can run now, and if not, why (shown in the palette).
    fn can(&self, command: Command) -> Result<(), &'static str> {
        self.can_on(command, self.targets())
    }

    /// Whether `command` can act on messages `targets` (those of a right-click menu), and if not, why.
    fn can_on(&self, command: Command, targets: Vec<MessageId>) -> Result<(), &'static str> {
        let many = targets.len() >= 2;
        let one = || match targets.first() {
            _ if many => Err("Several messages are picked"),
            None => Err("Open a message first"),
            Some(id) => Ok(*id),
        };
        let some = || if targets.is_empty() { Err("Open or pick a message first") } else { Ok(()) };
        // A source tab shows text, not the message: what acts on a message is for its own tab.
        if self.showing_source() && !matches!(command, Command::Palette | Command::NewMessage | Command::Settings | Command::Mail | Command::Contacts | Command::Calendar | Command::Tasks | Command::Attachments | Command::WorkOffline | Command::WorkOnline | Command::CloseTab | Command::PreviousTab | Command::NextTab | Command::AllInboxes | Command::FindInSource | Command::SelectAll) {
            return Err("Not in the source of a message");
        }
        // Out of Mail the list and the reader are not on screen: what acts on them waits.
        if self.section != Section::Mail && !matches!(command, Command::Palette | Command::NewMessage | Command::Settings | Command::Mail | Command::Contacts | Command::Calendar | Command::Tasks | Command::Attachments | Command::WorkOffline | Command::WorkOnline | Command::CloseTab | Command::PreviousTab | Command::NextTab) {
            return Err("Go to Mail first");
        }
        match command {
            Command::Palette | Command::Search | Command::Settings | Command::Mail | Command::Contacts | Command::Calendar | Command::Tasks | Command::Attachments => Ok(()),
            Command::NewMessage if self.senders().is_empty() => Err("Add an account to send mail"),
            Command::NewMessage => Ok(()),
            // A message only selected, or still loading, is answered once its text is there.
            Command::Reply | Command::ReplyAll | Command::Forward => one().map(|_| ()),
            Command::Archive | Command::Trash | Command::ToggleRead | Command::Pin | Command::Star | Command::Label(_) => some(),
            Command::MakeTask => {
                one()?;
                self.default_task_list().map(drop)
            }
            Command::ClearLabels => {
                some()?;
                let any = targets.iter().any(|id| self.summary_of(*id).is_some_and(|m| !m.labels.is_empty()));
                if any { Ok(()) } else { Err("No labels on it") }
            }
            Command::MoveTo => {
                some()?;
                let accounts: std::collections::HashSet<u64> = targets.iter().filter_map(|id| self.serial_of(*id)).collect();
                if accounts.len() > 1 { Err("The messages are in different accounts") } else { Ok(()) }
            }
            Command::NewFolder if self.work_offline => Err("Working offline"),
            Command::NewFolder => if self.accounts.iter().any(|v| v.source.is_some()) { Ok(()) } else { Err("Add an account first") },
            Command::Undo => if self.pending.is_some() { Ok(()) } else { Err("Nothing to undo") },
            Command::Spam => {
                some()?;
                if self.role_of_all(&targets) == Role::Inbox { Ok(()) } else { Err("Only for mail in the Inbox") }
            }
            Command::NotSpam => {
                some()?;
                let back = |id: &MessageId| matches!(self.correction(*id), Some((Correction::NotSpam | Correction::OutOfSpam, _)));
                if targets.iter().all(back) { Ok(()) } else { Err("Only for mail in Spam or held as suspicious") }
            }
            Command::TrustSender => {
                let id = one()?;
                let key = self.summary_of(id).map(|m| screen::sender_key(&m.address)).unwrap_or_default();
                match self.role_of(id) {
                    Role::Junk => Err("Use Not spam for mail in Spam"),
                    Role::Sent | Role::Drafts => Err("Your own mail"),
                    _ if key.is_empty() => Err("The message has no sender address"),
                    _ if self.settings.mark_of(&key) == Some(true) => Err("Already trusted"),
                    _ => Ok(()),
                }
            }
            Command::CreateFilter => {
                let id = one()?;
                match self.role_of(id) {
                    Role::Sent | Role::Drafts => Err("Your own mail"),
                    _ if self.summary_of(id).is_none_or(|m| m.address.is_empty()) => Err("The message has no sender address"),
                    _ => Ok(()),
                }
            }
            Command::BlockSender => {
                let id = one()?;
                match self.role_of(id) {
                    Role::Junk => Err("Already in Spam"),
                    Role::Sent | Role::Drafts => Err("Your own mail"),
                    _ if self.summary_of(id).is_none_or(|m| m.address.is_empty()) => Err("The message has no sender address"),
                    _ => Ok(()),
                }
            }
            Command::ViewSource => one().map(|_| ()),
            Command::FindInSource => if self.showing_source() { Ok(()) } else { Err("Only in the source of a message") },
            Command::OpenInTab => one().and(if self.in_tab { Err("Already in a tab") } else { Ok(()) }),
            Command::OpenInFolder => one().and(if self.searching() || self.unified { Ok(()) } else { Err("Only for search results and All inboxes") }),
            Command::CloseTab => if self.current_tab() != BarTab::Mail { Ok(()) } else { Err("The mail's tab stays open") },
            Command::PreviousTab | Command::NextTab => if self.bar().len() > 1 { Ok(()) } else { Err("Nothing else is open in a tab") },
            Command::SelectAll => if self.showing_source() || !(self.in_tab || self.listed().is_empty()) { Ok(()) } else { Err("No list is shown") },
            Command::Refresh if self.work_offline => Err("Working offline"),
            Command::Refresh => if self.shown().is_empty() { Err("No folder is shown") } else { Ok(()) },
            Command::SwitchPane if !self.settings.reading_pane => Err("Messages open only in tabs"),
            Command::SwitchPane => if self.in_tab { Err("A message tab has no list") } else { Ok(()) },
            Command::AllInboxes => if self.accounts.len() >= 2 { Ok(()) } else { Err("Needs two accounts or more") },
            Command::WorkOffline => if self.work_offline { Err("Already working offline") } else { Ok(()) },
            Command::WorkOnline => if self.work_offline { Ok(()) } else { Err("Already online") },
        }
    }

    /// Runs `command`, from its key or the palette; [`Self::can`] said yes.
    fn run(&mut self, command: Command) {
        let targets = self.targets();
        // A command for one message: the open one, or the one a right-click menu is about.
        let one = (targets.len() == 1).then(|| targets[0]);
        let answer = |c| match c {
            Command::Reply => Action::Reply,
            Command::ReplyAll => Action::ReplyAll,
            _ => Action::Forward,
        };
        match command {
            Command::Palette => self.palette = Some(Palette::default()),
            Command::NewMessage => self.new_message(),
            Command::Reply | Command::ReplyAll | Command::Forward => {
                if let Some(id) = one {
                    self.request(self.latest_of(id), answer(command));
                }
            }
            Command::Archive => self.request_all(targets, Action::Archive),
            Command::Trash => self.request_all(targets, Action::Trash),
            Command::MoveTo => self.palette = Some(Palette { moving: targets, ..Palette::default() }),
            Command::NewFolder => {
                // In the account shown, at the top; the dialog can change both.
                let serial = self.shown().first().map(|(s, _)| *s).filter(|s| self.view(*s).is_some_and(|v| v.source.is_some()));
                if let Some(serial) = serial.or_else(|| self.accounts.iter().find(|v| v.source.is_some()).map(|v| v.serial)) {
                    self.new_folder = Some(NewFolder { serial, parent: None, name: String::new(), busy: false, error: None, renaming: None });
                }
            }
            Command::Undo => self.undo(),
            Command::ToggleRead => {
                let unread = targets.iter().any(|id| self.summary_of(*id).is_some_and(|m| m.unread));
                self.request_all(targets, Action::Unread(!unread));
            }
            Command::MakeTask => {
                if let Some(id) = one {
                    self.make_task_of(id);
                }
            }
            Command::Pin => {
                // Pins them unless every one is pinned already.
                let pinned = targets.iter().all(|id| self.summary_of(*id).is_some_and(|m| m.pinned));
                self.request_all(targets, Action::Pin(!pinned));
            }
            Command::Star => {
                let starred = targets.iter().all(|id| self.summary_of(*id).is_some_and(|m| m.starred));
                self.request_all(targets, Action::Star(!starred));
            }
            // On unless every one has it already.
            Command::Label(n) => {
                let Some((keyword, ..)) = theme::labels().into_iter().nth(usize::from(n).saturating_sub(1)) else { return };
                let has = targets.iter().all(|id| self.summary_of(*id).is_some_and(|m| m.labels.contains(&keyword)));
                self.request_all(targets, Action::Keyword(keyword, !has));
            }
            Command::ClearLabels => {
                let mut keywords: Vec<String> = targets.iter().filter_map(|id| self.summary_of(*id)).flat_map(|m| m.labels.clone()).collect();
                keywords.sort();
                keywords.dedup();
                for keyword in keywords {
                    let with: Vec<MessageId> = targets.iter().copied().filter(|id| self.summary_of(*id).is_some_and(|m| m.labels.contains(&keyword))).collect();
                    self.request_all(with, Action::Keyword(keyword, false));
                }
            }
            Command::Spam if targets.len() >= 2 => self.request_all(targets, Action::Spam),
            Command::Spam => {
                if let Some(id) = one {
                    self.correct(id, Correction::Spam);
                }
            }
            Command::NotSpam => {
                for id in targets {
                    if let Some((choice, _)) = self.correction(id) {
                        self.correct(id, choice);
                    }
                }
            }
            Command::TrustSender => {
                if let Some(id) = one {
                    self.trust(id);
                }
            }
            Command::BlockSender => self.confirm_block = one,
            Command::CreateFilter => {
                // Settings › Filters for the message's account, with a filter on its sender to finish.
                let found = one.and_then(|id| Some((self.view(self.serial_of(id)?)?.account.key(), self.summary_of(id)?.address.clone())));
                if let Some((account, address)) = found {
                    self.filter_account.clone_from(&account);
                    self.filter_edit = Some((None, Filter { account, enabled: true, all: true, conditions: vec![beavermail_core::Condition::From(address)], ..Filter::default() }));
                    self.show_settings = true;
                    self.settings_page = SettingsPage::Filters;
                }
            }
            Command::ViewSource => {
                if let Some(id) = one {
                    self.view_source(id);
                }
            }
            Command::FindInSource => {
                if let Some(view) = &mut self.source_view {
                    view.find.get_or_insert_with(Find::default).focus = true;
                }
            }
            Command::OpenInTab => {
                if let Some(id) = one {
                    self.open_message(id, true);
                }
            }
            Command::OpenInFolder => {
                if let Some(id) = one {
                    self.open_in_folder(id);
                }
            }
            Command::CloseTab => match self.current_tab() {
                BarTab::Section(section) => self.close_section(section),
                BarTab::Message(at) => self.close_tab(at),
                BarTab::Mail => {}
            },
            Command::PreviousTab => self.cycle_tabs(true),
            Command::NextTab => self.cycle_tabs(false),
            Command::SelectAll if self.showing_source() => {
                if let Some(view) = &mut self.source_view
                    && let Some(Ok(lines)) = &view.lines
                {
                    view.select = Selection::all(lines);
                }
            }
            Command::SelectAll => self.picked = self.listed(),
            Command::Search => self.focus_search = true,
            Command::Refresh => self.refresh(),
            Command::SwitchPane => self.pane = Some(if self.pane == Some(Pane::Reader) || self.message.is_none() { Pane::List } else { Pane::Reader }),
            Command::AllInboxes => {
                self.show_suspicious = false;
                self.show_all_inboxes();
            }
            Command::Settings => {
                self.show_settings = true;
                self.security.mode = None;
            }
            Command::WorkOffline => self.set_work_offline(true),
            Command::WorkOnline => self.set_work_offline(false),
            Command::Mail => {
                self.return_to = None;
                self.go_to(BarTab::Mail);
            }
            Command::Contacts => {
                self.return_to = None;
                self.section = Section::Contacts;
            }
            Command::Tasks => {
                self.return_to = None;
                self.section = Section::Tasks;
            }
            Command::Attachments => {
                self.return_to = None;
                self.section = Section::Attachments;
                self.library.files = None;
            }
            Command::Calendar => {
                self.return_to = None;
                self.section = Section::Calendar;
                self.calendar_morning = true;
            }
        }
    }

    /// Adds the account, or applies an edit. The password goes to the credential store first and
    /// the settings file second, so a failure never leaves one without the other.
    /// Saves the form as a new or changed account and returns the serial it is shown under now.
    fn save_account(&mut self, form: &NewAccount) -> Result<u64, String> {
        let mut account = form.build()?;
        let editing = form.editing.and_then(|serial| self.accounts.iter().position(|v| v.serial == serial));
        let old = editing.map(|at| self.accounts[at].account.clone());
        // Chosen in the Folders dialog, which saves them itself.
        account.hidden_folders = old.as_ref().map(|o| o.hidden_folders.clone()).unwrap_or_default();
        if self.accounts.iter().enumerate().any(|(i, v)| Some(i) != editing && v.account.key() == account.key()) {
            return Err("this account is already configured".into());
        }
        let mut all: Vec<Account> = self.accounts.iter().map(|v| v.account.clone()).collect();
        if let Some(at) = editing
            && form.password.is_empty()
            && form.smtp_password.is_empty()
            && old.as_ref().is_some_and(|o| o.key() == account.key() && o.imap == account.imap && o.smtp == account.smtp && o.smtp_user == account.smtp_user)
        {
            // Name, address, signature or sync choices only: the password, the connection and the open folder stay as they are.
            all[at] = account.clone();
            store::save(&all)?;
            if let Some(source) = &self.accounts[at].source {
                source.set_archive(&account.archive, account.archive_by_year);
            }
            self.accounts[at].account = account;
            return Ok(self.accounts[at].serial);
        }
        let password = match (&old, form.password.is_empty()) {
            (Some(old), true) => store::password(old)?, // moving the stored password to the new key
            _ => form.password.clone(),
        };
        let smtp_password = match (&account.smtp_user, &old, form.smtp_password.is_empty()) {
            (None, ..) => None,
            (Some(_), _, false) => Some(form.smtp_password.clone()),
            (Some(_), Some(old), true) if old.smtp_user.is_some() => Some(store::smtp_password(old)?), // kept, or moved to the new key
            (Some(_), ..) => return Err("enter the password for the outgoing server".into()),
        };
        store::set_password(&account, &password)?;
        match &smtp_password {
            Some(smtp) => store::set_smtp_password(&account, smtp)?,
            None => store::forget_smtp_password(&account)?, // the same login as the incoming server again
        }
        match editing {
            Some(at) => all[at] = account.clone(),
            None => all.push(account.clone()),
        }
        let key_changed = old.as_ref().is_none_or(|o| o.key() != account.key());
        if let Err(e) = store::save(&all) {
            if key_changed {
                let _ = store::forget_password(&account); // do not leave a secret without settings
            }
            return Err(e);
        }
        let Some(at) = editing else {
            return Ok(self.add_view(account));
        };
        let old = self.accounts.remove(at);
        old.progress.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        old.watch_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if key_changed {
            let _ = store::forget_password(&old.account);
            self.forget_archive(&old.account); // its UIDs mean nothing on another server
        }
        let serial = self.insert_view(account, Some(at));
        if self.selected.is_some_and(|(s, _)| s == old.serial) {
            self.selected = None;
            self.messages.clear();
            self.message = None;
            self.body = None;
        }
        if self.unified {
            self.show_all(self.unified_role); // its mail under the new connection
        }
        if let Some(compose) = &mut self.compose
            && compose.from == old.serial
        {
            compose.from = serial;
        }
        Ok(serial)
    }

    /// Deletes everything downloaded for an account: its index rows and its message files.
    fn forget_archive(&mut self, account: &Account) {
        let key = account.key();
        let result = self.archive.forget_account(&key).and_then(|()| self.vault.remove_dir(&beavermail_vault::account_path(&key)));
        if let Err(e) = result {
            self.error = Some(e.to_string());
        }
    }

    fn remove_account(&mut self, serial: u64) {
        let Some(position) = self.accounts.iter().position(|v| v.serial == serial) else { return };
        let view = self.accounts.remove(position);
        self.tabs.retain(|t| t.serial != serial);
        if self.open_tab().is_none() {
            self.message = None;
            self.body = None;
        }
        view.progress.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        view.watch_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.forget_archive(&view.account);
        let all: Vec<Account> = self.accounts.iter().map(|v| v.account.clone()).collect();
        if let Err(e) = store::save(&all).and_then(|()| store::forget_password(&view.account)) {
            self.error = Some(e);
        }
        if self.selected.is_some_and(|(s, _)| s == serial) {
            self.selected = None;
            self.messages.clear();
            self.message = None;
            self.body = None;
        }
        if self.unified {
            self.show_all(self.unified_role); // without the account's mail
        }
    }

    fn apply(&mut self, event: Event) {
        if let Event::Done(serial, _, Some((id, _)), _) = &event
            && let Some(at) = self.in_flight.iter().position(|c| c.0 == *serial && c.2 == *id)
        {
            self.in_flight.remove(at);
        }
        // A move made: the message stays listed where it went until that folder is read again, now. One
        // refused is back where it was.
        match &event {
            Event::Done(serial, _, Some((id, action)), Ok(())) if action.removes() => {
                let to = self.moved.get_mut(id).map(|m| {
                    m.confirmed = true;
                    m.to.clone()
                });
                let folder = to.flatten().and_then(|to| {
                    let view = self.view(*serial)?;
                    Some((view.source.clone()?, view.mailboxes.iter().position(|m| m.name == to)?, to))
                });
                match folder {
                    Some((source, index, to)) => self.start_sync(*serial, index, source, to),
                    // Deleted for good, or into a folder not listed yet: nowhere to show it.
                    None => drop(self.moved.remove(id)),
                }
            }
            Event::Done(serial, _, Some((id, _)), Err(e)) if !matches!(e, MailError::Offline(_)) => {
                if let Some(moving) = self.moved.remove(id) {
                    let here = self.archive.locate(*id).ok().flatten().map(|at| at.folder);
                    self.shift(*serial, moving.to.as_deref(), -1, moving.summary.unread);
                    self.shift(*serial, here.as_deref(), 1, moving.summary.unread);
                }
            }
            // The folder they went to has them in the archive now.
            Event::Synced(serial, index, Ok(_)) => {
                let name = self.view(*serial).and_then(|v| v.mailboxes.get(*index)).map(|m| m.name.clone());
                self.moved.retain(|_, m| !(m.confirmed && m.serial == *serial && m.to.is_some() && m.to == name));
            }
            _ => {}
        }
        // A folder emptied (or not): the server's counts say again.
        if let Event::Done(serial, index, None, _) = &event
            && let Some(name) = self.view(*serial).and_then(|v| v.mailboxes.get(*index)).map(|m| m.name.clone())
        {
            self.emptying.remove(&(*serial, name));
        }
        match event {
            Event::ContactsFile(book, Some((file, text))) => self.read_contacts(book, file, &text),
            Event::ContactsFile(_, None) => {}
            Event::OpenReminder(uid, start, task) => {
                self.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                self.open_reminder(&uid, start, task);
            }
            Event::Subscribed(serial, result) => match result {
                Ok(()) => self.refresh_folders(serial), // shown as chosen, and saved here once listed
                Err(e) => self.error = Some(format!("Could not change the folders shown: {e}")),
            },
            Event::Mailboxes(serial, result, fresh) => {
                let selected_name = self.selected.filter(|(s, _)| *s == serial).and_then(|(_, i)| self.view(serial)?.mailboxes.get(i)).map(|m| m.name.clone());
                if serial == LOCAL_SERIAL {
                    // Only the archive to read: the list as it is, the folder shown found again by its name.
                    if let (Ok(mut mailboxes), Some(view)) = (result, self.here.as_mut()) {
                        mailboxes.sort_by_key(|m| (views::folder_rank(m.role), m.name.clone()));
                        view.mailboxes = mailboxes;
                        if let Some(name) = selected_name {
                            self.selected = view.mailboxes.iter().position(|m| m.name == name).map(|i| (serial, i));
                        }
                    }
                    return;
                }
                if fresh && result.is_ok() {
                    self.keep_hidden_folders(serial);
                }
                // Folders whose count changed on the server since it last said: brought up to date in the
                // background, so their list is ready when opened. The Inbox has its own watch.
                let mut result = result;
                let mut changed = Vec::new();
                if let (Ok(mailboxes), Some(view)) = (result.as_mut(), self.accounts.iter_mut().find(|v| v.serial == serial)) {
                    if fresh {
                        changed = mailboxes.iter().filter(|m| m.role != Role::Inbox && view.server_totals.get(&m.name).is_some_and(|t| *t != m.total)).map(|m| m.name.clone()).collect();
                    }
                    // The archive keeps the server's count of each folder from the last time it answered.
                    if fresh || view.server_totals.is_empty() {
                        view.server_totals = mailboxes.iter().map(|m| (m.name.clone(), m.total)).collect();
                    }
                }
                if fresh && let Ok(mailboxes) = result.as_mut() {
                    self.with_unconfirmed(serial, mailboxes);
                }
                let Some(view) = self.accounts.iter_mut().find(|v| v.serial == serial) else { return };
                if !fresh && !view.mailboxes.is_empty() {
                    // The archive only has fresher counts of what is stored; the server's unread counts stay.
                    if let Ok(cached) = result {
                        for folder in &mut view.mailboxes {
                            if let Some(row) = cached.iter().find(|c| c.name == folder.name) {
                                folder.stored = row.stored;
                            }
                        }
                    }
                    return;
                }
                let mut download = false;
                let lost = fresh && matches!(result, Err(MailError::Offline(_)));
                let unread_before = view.mailboxes.iter().find(|m| m.role == Role::Inbox).map(|m| m.unread);
                match result {
                    Ok(mut mailboxes) => {
                        download = fresh;
                        // New mail since the last time the server was asked (not the first answer).
                        let unread_now = mailboxes.iter().find(|m| m.role == Role::Inbox).map(|m| m.unread);
                        if fresh && let (Some(before), Some(now)) = (unread_before, unread_now) && now > before && !view.mailboxes.is_empty() {
                            self.notice = Some((format!("{} new message{}", now - before, if now - before == 1 { "" } else { "s" }), std::time::Instant::now()));
                        }
                        // Same order for the archive's list and the server's, so a position means the same folder.
                        mailboxes.sort_by_key(|m| (views::folder_rank(m.role), m.name.clone()));
                        view.mailboxes = mailboxes;
                        view.error = None;
                        if fresh {
                            view.offline = None; // the server answered
                        }
                        let inbox = view.mailboxes.iter().position(|m| m.role == Role::Inbox).unwrap_or(0);
                        let joins = view.mailboxes.iter().position(|m| m.role == self.unified_role);
                        let moved = selected_name.and_then(|name| view.mailboxes.iter().position(|m| m.name == name));
                        let gone = self.selected.is_some_and(|(s, _)| s == serial) && moved.is_none() && !view.mailboxes.is_empty();
                        if self.selected.is_some_and(|(s, _)| s == serial) {
                            self.selected = moved.map(|i| (serial, i));
                            // The folder shown went (hidden here, or deleted elsewhere): its account's Inbox instead.
                            if gone {
                                self.select_mailbox(serial, inbox);
                            }
                        } else if self.unified {
                            // An account whose folders arrive after All inboxes was opened joins it now.
                            if let Some(folder) = joins.filter(|_| !self.origin.values().any(|s| *s == serial)) {
                                self.load_folder(serial, folder);
                            }
                        } else if self.selected.is_none() && !view.mailboxes.is_empty() {
                            if self.accounts.len() >= 2 { self.show_all_inboxes() } else { self.select_mailbox(serial, inbox) }
                        }
                    }
                    Err(MailError::Offline(why)) => (view.offline, view.error) = (Some(why), None),
                    Err(e) => view.error = Some(e.to_string()),
                }
                if lost {
                    self.retry_later(serial);
                }
                if download {
                    if let Some(view) = self.view_mut(serial) {
                        view.retry_wait = RETRY_FIRST;
                    }
                    self.start_download(serial);
                    self.start_watch(serial);
                    self.send_outbox(serial);
                    self.check_saved_drafts(serial);
                }
                for name in changed {
                    if let Some(view) = self.view(serial)
                        && let (Some(source), Some(index)) = (view.source.clone(), view.mailboxes.iter().position(|m| m.name == name))
                    {
                        self.start_sync(serial, index, source, name);
                    }
                }
            }
            Event::Retried(serial, result) => {
                if let Some(view) = self.view_mut(serial) {
                    view.retrying = false;
                }
                self.apply(Event::Mailboxes(serial, result, true));
            }
            Event::FoundOnServer(seq, serial, found) => self.apply(Event::Found(seq, serial, Ok(found))),
            Event::ServerSearched(seq, serial, result) => {
                if seq != self.server_seq {
                    return; // stopped, or another search since
                }
                self.server_progress.retain(|(s, _)| *s != serial);
                if let Err(e) = result {
                    let name = self.view(serial).map_or_else(String::new, |v| format!(" for {}", v.account.address()));
                    self.error = Some(format!("Could not search the server{name}: {e}"));
                }
            }
            Event::Found(seq, serial, result) => {
                if seq != self.search_seq {
                    return; // an answer to a query that has been changed since
                }
                if self.hits_seq != seq {
                    self.hits.clear();
                    self.hits_seq = seq;
                }
                match result {
                    Ok(found) => {
                        // As the list: the Inbox without what is held as suspicious, Suspicious only that.
                        let want = if self.show_suspicious { screen::Place::Spam } else { screen::Place::Inbox };
                        let holding = self.holding();
                        let fits = |h: &Hit| !holding || self.screening.get(&h.message.id).map_or(!self.show_suspicious, |s| s.place == want);
                        // The servers answer with what the archive found too.
                        let found: Vec<Hit> = found.into_iter().filter(|h| fits(h) && !self.hits.iter().any(|(s, x)| *s == serial && x.message.id == h.message.id)).collect();
                        self.hits.extend(found.into_iter().map(|h| (serial, h)));
                        self.hits.sort_by_key(|(_, h)| std::cmp::Reverse(h.message.timestamp));
                        self.hits.truncate(300);
                        self.hits = ordered(std::mem::take(&mut self.hits), self.sort(), |(_, h)| (&h.message, h.message.timestamp));
                    }
                    Err(e) => self.error = Some(format!("Search failed: {e}")),
                }
            }
            Event::Changed(serial) => {
                // Bring the Inbox up to date and refresh the counts; the list reloads if the Inbox is open.
                if let Some(view) = self.view(serial)
                    && let Some(source) = view.source.clone()
                    && let Some((index, name)) = view.mailboxes.iter().enumerate().find(|(_, m)| m.role == Role::Inbox).map(|(i, m)| (i, m.name.clone()))
                {
                    let folders = source.clone();
                    self.spawn(async move { Event::Mailboxes(serial, folders.mailboxes().await, true) });
                    self.start_sync(serial, index, source, name);
                }
            }
            Event::Downloaded(serial, result) => {
                match result {
                    Ok(()) => {}
                    // The status bar already says the stored mail is locked.
                    Err(MailError::Auth(_)) if self.vault.is_locked() => {}
                    Err(MailError::Offline(why)) => self.went_offline(serial, why),
                    Err(e) => self.error = Some(format!("Downloading mail stopped: {e}")),
                }
                // Previews arrive with the files.
                if let Some((s, index)) = self.shown().into_iter().find(|(s, _)| *s == serial)
                    && let Some(view) = self.view(s)
                    && let (Some(source), Some(name)) = (view.source.clone(), view.mailboxes.get(index).map(|m| m.name.clone()))
                {
                    let counts = source.clone();
                    self.list(serial, index, source, name);
                    self.spawn(async move { Event::Mailboxes(serial, counts.cached_mailboxes().await, false) });
                }
            }
            Event::Filtered(serial, upto, matched, moved, error) => {
                self.filtering.remove(&serial);
                // Run now says what it did, even when nothing matched or nothing moved.
                let ran_now = upto.is_none() && self.running_filter.take().is_some();
                if let (Some(upto), Some(key)) = (upto, self.view(serial).map(|v| v.account.key())) {
                    self.settings.filtered_upto.insert(key, upto);
                    self.save_settings();
                }
                if let Some(error) = error {
                    self.error = Some(format!("A filter could not finish: {error}"));
                }
                let plural = |n: usize| if n == 1 { "" } else { "s" };
                if ran_now {
                    let text = match (matched, moved) {
                        (0, _) => "No mail in the Inbox matches the filter".to_owned(),
                        (n, 0) => format!("Filter applied to {n} message{}", plural(n)),
                        (n, m) => format!("Filter applied to {n} message{}, {m} moved", plural(n)),
                    };
                    self.notice = Some((text, std::time::Instant::now()));
                } else if moved > 0 {
                    self.notice = Some((format!("Filters moved {moved} message{}", plural(moved)), std::time::Instant::now()));
                }
                // The unread counts are the server's: asked again, or the Inbox keeps counting what moved away.
                if moved > 0
                    && let Some(source) = self.view(serial).and_then(|v| v.source.clone())
                {
                    self.spawn(async move { Event::Mailboxes(serial, source.mailboxes().await, true) });
                }
                // What they changed shows in the list and the counts.
                if let Some((_, index)) = self.shown().into_iter().find(|(s, _)| *s == serial)
                    && let Some(view) = self.view(serial)
                    && let (Some(source), Some(name)) = (view.source.clone(), view.mailboxes.get(index).map(|m| m.name.clone()))
                {
                    let counts = source.clone();
                    self.list(serial, index, source, name);
                    self.spawn(async move { Event::Mailboxes(serial, counts.cached_mailboxes().await, false) });
                }
            }
            Event::Synced(serial, index, result) => {
                self.syncing = self.syncing.saturating_sub(1);
                if let Ok(report) = &result
                    && let Some(view) = self.view_mut(serial)
                    && view.mailboxes.get(index).is_some_and(|m| m.role == Role::Inbox)
                {
                    view.quota = report.quota;
                    self.run_filters(serial, None);
                }
                if !self.shows(serial, index) {
                    return;
                }
                match result {
                    Ok(report) => {
                        if let Some(view) = self.view_mut(serial) {
                            view.offline = None; // the server answered
                        }
                        let Some(view) = self.view(serial) else { return };
                        let (Some(source), Some(name)) = (view.source.clone(), view.mailboxes.get(index).map(|m| m.name.clone())) else { return };
                        self.list(serial, index, source.clone(), name.clone());
                        let counts = source.clone();
                        self.spawn(async move { Event::Mailboxes(serial, counts.cached_mailboxes().await, false) });
                        if report.remaining > 0 {
                            self.start_sync(serial, index, source, name);
                        }
                    }
                    Err(MailError::Offline(why)) => self.went_offline(serial, why),
                    Err(e) => self.error = Some(e.to_string()),
                }
            }
            Event::Messages(serial, index, result, kept) if self.shows(serial, index) => match result {
                Ok(messages) => {
                    let (began, count) = (std::time::Instant::now(), messages.len());
                    self.screening.extend(kept);
                    // This account's part of the list is replaced; the others' stay (All inboxes).
                    let origin = &self.origin;
                    self.messages.retain(|m| origin.get(&m.id).is_some_and(|s| *s != serial));
                    self.origin.extend(messages.iter().map(|m| (m.id, serial)));
                    let waiting = actions::leaving(self.pending.as_ref(), &self.in_flight, &self.offline_changes);
                    self.messages.extend(messages.into_iter().filter(|m| !waiting.contains(&m.id)));
                    // And those moved here that the archive of this folder does not have yet.
                    let folder = self.view(serial).and_then(|v| v.mailboxes.get(index)).map(|m| m.name.clone());
                    let arriving: Vec<MessageSummary> = self.moved.iter().filter(|(id, m)| m.serial == serial && m.to.is_some() && m.to == folder && !self.messages.iter().any(|x| x.id == **id)).map(|(_, m)| m.summary.clone()).collect();
                    for message in arriving {
                        self.origin.insert(message.id, serial);
                        let at = self.messages.iter().position(|m| m.timestamp < message.timestamp).unwrap_or(self.messages.len());
                        self.messages.insert(at, message);
                    }
                    if self.unified {
                        self.messages.sort_by_key(|m| std::cmp::Reverse(m.timestamp));
                    }
                    self.error = None;
                    let merged = began.elapsed();
                    self.screen_inbox(serial, index);
                    let screened = began.elapsed();
                    if let Some(id) = self.open_when_listed.filter(|id| self.messages.iter().any(|m| m.id == *id)) {
                        self.open_when_listed = None;
                        self.select_message(id);
                        self.list_reveal = self.listed().iter().position(|i| self.conversations.same(*i, id) || *i == id);
                    }
                    if began.elapsed() > std::time::Duration::from_millis(30) {
                        log::debug!("list of {count}: merged in {merged:.0?}, spam checks started in {:.0?}, opened in {:.0?}", screened - merged, began.elapsed() - screened);
                    }
                    if !std::mem::replace(&mut self.first_list_logged, true) {
                        log::debug!("start: first list ({count} messages) in {:.0?} after start", diag::since_start());
                    }
                }
                Err(e) => self.error = Some(e.to_string()),
            },
            Event::SentList(serial, index, result) if self.shows(serial, index) => {
                // Without it a conversation shows only the folder's side; not worth an error.
                let origin = &self.origin;
                self.sent.retain(|m| origin.get(&m.id).is_some_and(|s| *s != serial));
                let sent = result.unwrap_or_default();
                self.origin.extend(sent.iter().map(|m| (m.id, serial)));
                self.sent.extend(sent);
            }
            Event::Screened(serial, index, result) if self.shows(serial, index) => {
                self.checking = false;
                match result {
                    Ok(verdicts) => {
                        self.screening.extend(verdicts);
                        self.move_marked_spam();
                    }
                    Err(e) => {
                        // Without verdicts the Inbox shows everything rather than hiding mail.
                        self.screening.clear();
                        self.error = Some(format!("The spam checks could not run, so the Inbox shows all mail: {e}"));
                    }
                }
            }
            Event::Unfolded(id, result) => {
                if let Some(unfolded) = self.unfolded.iter_mut().find(|u| u.id == id) {
                    unfolded.body = Some(result.map(|p| OpenBody::new(*p)).map_err(|e| e.to_string()));
                }
            }
            Event::Answer(serial, id, action, result) => match result {
                Ok(body) => self.answer_with(serial, id, action, &body),
                Err(MailError::Offline(why)) => {
                    self.went_offline(serial, why);
                    self.error = Some("The message is not stored on this computer, and the server cannot be reached to answer it.".into());
                }
                Err(e) => self.error = Some(format!("Could not read the message to answer it: {e}")),
            },
            Event::Source(id, result) => {
                if let Some(view) = self.source_view.as_mut().filter(|v| v.id == id) {
                    view.size = result.as_ref().map_or(0, Vec::len);
                    view.lines = Some(result.map(|raw| String::from_utf8_lossy(&raw).lines().map(str::to_owned).collect()).map_err(|e| e.to_string()));
                }
            }
            Event::Body(serial, id, result) if self.message == Some(id) && self.open_tab().is_some_and(|t| t.serial == serial) =>
            {
                match result {
                    Ok(prepared) => self.body = Some(OpenBody::new(*prepared)),
                    Err(MailError::Offline(why)) => {
                        self.went_offline(serial, why);
                        self.body_failed = Some((id, "It is not stored on this computer, and the server cannot be reached. It opens once it can.".into()));
                    }
                    Err(e) => self.body_failed = Some((id, e.to_string())),
                }
            }
            // No connection: the change waits and is made when the server answers again.
            Event::FolderMade(serial, Ok(full)) => {
                if self.new_folder.as_ref().is_some_and(|f| f.serial == serial) {
                    self.new_folder = None;
                }
                let title = views::folder_title(&full, Role::Other, self.view(serial).and_then(AccountView::delimiter));
                self.notice = Some((format!("Folder {title} created"), std::time::Instant::now()));
                self.refresh_folders(serial);
            }
            Event::FolderRenamed(serial, from, Ok(to)) => {
                if self.new_folder.as_ref().is_some_and(|f| f.serial == serial) {
                    self.new_folder = None;
                }
                self.folder_renamed(serial, &from, &to);
                let title = views::folder_title(&to, Role::Other, self.view(serial).and_then(AccountView::delimiter));
                self.notice = Some((format!("Folder renamed to {title}"), std::time::Instant::now()));
            }
            Event::FolderTrashed(serial, name, Ok(to)) => {
                self.folder_renamed(serial, &name, &to);
                let title = views::folder_title(&name, Role::Other, self.view(serial).and_then(AccountView::delimiter));
                self.notice = Some((format!("Folder {title} moved to Trash"), std::time::Instant::now()));
            }
            Event::FolderTrashed(_, _, Err(MailError::Offline(why))) => self.error = Some(format!("The folder was not moved to Trash: {why}")),
            // The server keeps no folders in its trash: the user is asked again, about deleting it for good.
            Event::FolderTrashed(serial, name, Err(e)) => self.confirm_folder_delete = Some((serial, name, Some(e.to_string()))),
            Event::FolderRenamed(serial, _, Err(e)) | Event::FolderDeleted(serial, _, Err(e)) => match self.new_folder.as_mut().filter(|f| f.serial == serial) {
                Some(form) => (form.busy, form.error) = (false, Some(e.to_string())),
                None => self.error = Some(format!("The folder was not changed: {e}")),
            },
            Event::FolderDeleted(serial, name, Ok(())) => {
                let delimiter = self.view(serial).and_then(AccountView::delimiter);
                let shown = self.selected.filter(|(s, _)| *s == serial).and_then(|(_, i)| self.view(serial)?.mailboxes.get(i)).map(|m| m.name.clone());
                // The folder shown went: the Inbox takes its place.
                if shown.is_some_and(|open| open == name || views::is_inside(&open, &name, delimiter))
                    && let Some(inbox) = self.view(serial).and_then(|v| v.mailboxes.iter().position(|m| m.role == Role::Inbox))
                {
                    self.select_mailbox(serial, inbox);
                }
                // Gone from the sidebar at once, not when the server's list comes; the folder shown keeps
                // its place by name, as positions move.
                let shown = self.selected.filter(|(s, _)| *s == serial).and_then(|(_, i)| self.view(serial)?.mailboxes.get(i)).map(|m| m.name.clone());
                if let Some(view) = self.view_mut(serial) {
                    view.mailboxes.retain(|m| m.name != name && !views::is_inside(&m.name, &name, delimiter));
                    if let Some(open) = shown {
                        self.selected = view.mailboxes.iter().position(|m| m.name == open).map(|i| (serial, i));
                    }
                }
                self.notice = Some((format!("Folder {} deleted", views::folder_title(&name, Role::Other, delimiter)), std::time::Instant::now()));
                self.refresh_folders(serial);
            }
            Event::FolderMade(serial, Err(e)) => match self.new_folder.as_mut().filter(|f| f.serial == serial) {
                Some(form) => (form.busy, form.error) = (false, Some(e.to_string())),
                None => self.error = Some(format!("The folder was not created: {e}")),
            },
            Event::Done(serial, index, Some(change), Err(MailError::Offline(why))) => {
                self.went_offline(serial, why);
                self.offline_changes.push((serial, index, change.0, change.1));
                self.save_offline();
            }
            Event::Done(serial, index, change, Err(e)) => {
                // Trash refused for a full mailbox: deleting for good is what frees space, offered beside the error.
                match change {
                    Some((id, Action::Trash)) if matches!(e, MailError::Full(_)) && self.view(serial).and_then(|v| v.source.as_ref()).is_some_and(|s| s.purges()) => {
                        self.full_trash.push(id);
                        let count = self.full_trash.len();
                        self.error = Some(format!("{} not moved to Trash: the mailbox on the server is full.", if count == 1 { "The message was".to_owned() } else { format!("{count} messages were") }));
                    }
                    _ => {
                        self.full_trash.clear();
                        self.error = Some(e.to_string());
                    }
                }
                // Show what the server really has.
                if self.unified && self.shows(serial, index) {
                    self.show_all(self.unified_role);
                } else if self.selected == Some((serial, index)) {
                    self.select_mailbox(serial, index);
                }
            }
            // Emptying Spam or Trash: some servers move them to Trash instead, so the counts are asked again.
            Event::Done(serial, _, None, Ok(())) => {
                if let Some(source) = self.view(serial).and_then(|v| v.source.clone()) {
                    self.spawn(async move { Event::Mailboxes(serial, source.mailboxes().await, true) });
                }
            }
            Event::Done(serial, _, Some(_), Ok(())) => {
                let confirmed = self.confirmed.entry(serial).or_default();
                *confirmed += 1;
                let seen = *confirmed;
                self.spawn(async move {
                    tokio::time::sleep(RECOUNT_WAIT).await;
                    Event::Recount(serial, seen)
                });
            }
            // The run of changes is over: the list as the archive has it now, the counts as the server does,
            // which also takes in the folders the mail went to.
            Event::Recount(serial, seen) => {
                if self.confirmed.get(&serial) != Some(&seen) || self.in_flight.iter().any(|c| c.0 == serial) {
                    return; // a later change asks instead
                }
                let Some(source) = self.view(serial).and_then(|v| v.source.clone()) else { return };
                if let Some((_, index)) = self.shown().into_iter().find(|(s, _)| *s == serial)
                    && let Some(name) = self.view(serial).and_then(|v| v.mailboxes.get(index)).map(|m| m.name.clone())
                {
                    self.list(serial, index, source.clone(), name);
                }
                self.spawn(async move { Event::Mailboxes(serial, source.mailboxes().await, true) });
            }
            Event::Vault(outcome) => self.apply_vault(outcome),
            Event::Thumb(key, picture) => {
                let thumb = match picture {
                    Some(picture) => library::Thumb::Ready(self.ctx.load_texture("library_thumb", picture, egui::TextureOptions::LINEAR)),
                    None => library::Thumb::Missing,
                };
                self.library.thumbs.insert(key, thumb);
            }
            Event::Attachment(result) => match result {
                Ok((name, bytes)) => match attachments::open(&self.open_dir, &name, &bytes) {
                    Ok(()) => self.notice = Some((format!("Opening {}", attachments::safe_name(&name)), std::time::Instant::now())),
                    Err(e) => self.error = Some(e),
                },
                Err(e) => self.error = Some(format!("Could not get the attachment: {e}")),
            },
            Event::DraftPushed(serial, id, snapshot, result) => {
                if let Some(compose) = self.compose.as_mut().filter(|c| c.id == id) {
                    compose.pushing = false;
                    if result.is_ok() && snapshot != 0 {
                        compose.server_saved = snapshot;
                    }
                }
                if let Some(key) = self.view(serial).map(|v| v.account.key())
                    && result.is_ok()
                {
                    if snapshot == 0 {
                        // A copy removed: nothing left to delete there.
                        let _ = drafts::set_deleted(&self.vault, &key, &id, false);
                    } else if let Some(draft) = drafts::load(&self.vault, &key, &id) {
                        // The draft here is the server's now, when it still holds the text that went up.
                        if !draft.on_server && compose::Compose::from_draft(serial, draft.clone()).snapshot() == snapshot {
                            let _ = drafts::save(&self.vault, &key, &drafts::DraftData { on_server: true, ..draft });
                            self.read_drafts();
                        }
                    } else if self.compose.as_ref().is_none_or(|c| c.id != id) {
                        // A copy that was being stored while the draft was discarded would live on.
                        self.delete_on_server(serial, &key, &id);
                    }
                }
                match result {
                    Ok(()) => {
                        self.draft_error = None;
                        // The account's Drafts folder changed: bring that into the list.
                        if let Some(view) = self.view(serial)
                            && let Some(source) = view.source.clone()
                            && let Some((index, name)) = view.mailboxes.iter().enumerate().find(|(_, m)| m.role == Role::Drafts).map(|(i, m)| (i, m.name.clone()))
                        {
                            self.start_sync(serial, index, source, name);
                        }
                    }
                    Err(e) => self.draft_error = Some(e.to_string()),
                }
            }
            Event::MovedAcross(from, (to, index), id, result) => {
                self.moving_across = self.moving_across.saturating_sub(1);
                if matches!(result, Ok(()) | Err((_, true))) {
                    // Off the list it was in; the reader closes on it.
                    self.messages.retain(|m| m.id != id);
                    if self.message == Some(id) {
                        (self.message, self.body, self.in_tab) = (None, None, false);
                    }
                    self.picked.retain(|p| *p != id);
                }
                let place = |serial| if serial == LOCAL_SERIAL { "this computer".to_owned() } else { self.view(serial).map_or_else(|| "the other account".to_owned(), |v| v.account.address().to_owned()) };
                match &result {
                    Ok(()) if self.moving_across == 0 => self.notice = Some((format!("Moved to {}", place(to)), std::time::Instant::now())),
                    Ok(()) => {}
                    Err((e, true)) => self.error = Some(format!("Moved to {}, but it could not be taken off {}: {e}", place(to), place(from))),
                    Err((e, false)) => self.error = Some(format!("Could not move the message to {}: {e}", place(to))),
                }
                if self.moving_across == 0 {
                    for serial in [from, to] {
                        if let Some(source) = self.view(serial).and_then(|v| v.source.clone()) {
                            self.spawn(async move { Event::Mailboxes(serial, source.cached_mailboxes().await, false) });
                        }
                    }
                    // A server lists what was put in its folder once it is read again.
                    if to != LOCAL_SERIAL
                        && let Some((source, name)) = self.view(to).and_then(|v| Some((v.source.clone()?, v.mailboxes.get(index)?.name.clone())))
                    {
                        self.start_sync(to, index, source, name);
                    }
                }
            }
            Event::SavedDrafts(serial, result) => match result {
                Ok(saved) => self.reconcile_drafts(serial, &saved),
                Err(MailError::Offline(_)) => {} // asked again when the server answers
                Err(e) => self.draft_error = Some(e.to_string()),
            },
            Event::Picked(paths) => self.attach_files(paths),
            Event::FileStored(draft, slot, result) => {
                if let Some(compose) = self.compose.as_mut().filter(|c| c.id == draft) {
                    compose.file_done(&slot, result.is_ok());
                    if let Err(e) = result {
                        compose.error = Some(format!("Could not add the attachment: {e}"));
                    }
                }
            }
            Event::Checked(editing, tested, imap, smtp) => {
                let form = if editing.is_none() { self.form.as_mut() } else { self.account_edit.as_mut().filter(|f| f.editing == editing) };
                if let Some(check) = form.and_then(|f| f.check.as_mut()).filter(|c| c.tested == *tested) {
                    check.answers = Some((imap, smtp));
                }
            }
            Event::KeyFile(address, Some((name, file))) => {
                let certificate = [".p12", ".pfx"].iter().any(|e| name.to_lowercase().ends_with(e));
                match import_file(&file, certificate, None) {
                    Ok(data) => self.keep_key(&address, certificate, data),
                    Err(beavermail_crypto::ImportError::NeedsPassword) => self.key_dialogs.unlock = Some(encryption::Unlock { address, file, certificate, password: String::new(), error: None }),
                    Err(e) => self.error = Some(import_error(&e).to_owned()),
                }
            }
            Event::KeyFile(_, None) => {}
            Event::ContactPhoto(None) => {}
            Event::ContactPhoto(Some(Ok(photo))) => {
                for card in [self.contact_pane.as_mut(), self.card.as_mut()].into_iter().flatten() {
                    if let Some(editing) = card.editing.as_mut() {
                        editing.photo = Some(photo.clone());
                    }
                }
            }
            Event::ContactPhoto(Some(Err(e))) => self.error = Some(e),
            Event::ContactsSynced(key, result) => {
                self.contacts_syncing.remove(&key);
                match result {
                    Ok(_) => self.address_book = None, // read again, with what came
                    // No connection now: the next sync tries again, with nothing to tell.
                    Err(MailError::Offline(_)) => {}
                    Err(e) => self.error = Some(format!("Contacts could not be synced: {e}")),
                }
            }
            Event::TaskListMade(user, made) => match made {
                Ok(found) => {
                    let first = !self.settings.calendars.iter().any(|c| c.tasks_default);
                    let calendar = beavermail_core::CalendarSource { name: found.name, url: found.url.clone(), user: user.clone(), color: String::new(), shown: true, default: false, read_only: false, events: false, tasks: Some(true), tasks_default: first };
                    // Same server and login as the calendar the list was made beside: its password is the one kept.
                    if let Some(password) = self.settings.calendars.iter().find(|c| c.user == user && books::host(&c.url) == books::host(&found.url)).and_then(|c| store::calendar_password(c).ok()) {
                        let _ = store::set_calendar_password(&calendar, &password);
                    }
                    self.settings.calendars.push(calendar);
                    self.save_settings();
                    self.new_task_list = None;
                    self.task_filter = tasks::Filter::List(found.url.clone());
                    self.calendar_version += 1;
                    self.sync_calendars(Some(&found.url));
                }
                Err(e) => {
                    if let Some(form) = self.new_task_list.as_mut() {
                        (form.making, form.error) = (false, Some(format!("The server did not make it: {e}")));
                    }
                }
            },
            Event::CalendarsSynced(url, result) => {
                self.calendars_syncing.remove(&url);
                if self.tasks_resync.remove(&url) {
                    self.sync_calendars(Some(&url));
                }
                if result.is_ok() && !self.task_moves.is_empty() {
                    self.finish_task_moves();
                }
                match result {
                    Ok((done, holds)) => {
                        self.calendar_version += 1;
                        if let Some((events, tasks)) = holds
                            && let Some(c) = self.settings.calendars.iter_mut().find(|c| c.url == url)
                        {
                            // A calendar already used for events stays one, whatever the server says.
                            c.tasks = Some(tasks);
                            c.events |= events;
                            self.save_settings();
                        }
                        if done.lost > 0 {
                            self.error = Some(if done.lost == 1 { "A task changed here was deleted on the server meanwhile.".to_owned() } else { format!("{} tasks changed here were deleted on the server meanwhile.", done.lost) });
                        }
                    }
                    Err(MailError::Offline(_)) => {}
                    Err(e) => self.error = Some(format!("A calendar could not be synced: {e}")),
                }
            }
            Event::CalendarWritten(result) => {
                self.calendar_version += 1;
                match result {
                    Ok(()) => {}
                    Err(MailError::Offline(_)) => self.error = Some("The calendar's server cannot be reached: the event is not in it yet. Answer again once online.".into()),
                    Err(e) => self.error = Some(format!("The calendar could not be changed: {e}")),
                }
            }
            Event::CalendarLogin(server, result) => {
                let Some(login) = self.calendar_logins.get_mut(&server) else { return };
                login.checking = false;
                let kept = result.map_err(|e| format!("The server did not take it: {e}")).and_then(|()| {
                    let calendar = self.settings.calendars.iter().find(|c| calendars::server(c) == server).ok_or("The server is no longer in the list")?;
                    store::set_calendar_password(calendar, &login.password)
                });
                match kept {
                    Ok(()) => {
                        self.calendar_logins.remove(&server);
                        self.notice = Some((format!("Password saved for {server}"), std::time::Instant::now()));
                        self.sync_calendars(None);
                    }
                    Err(e) => login.error = Some(e),
                }
            }
            Event::CalendarsFound(found) => {
                if let Some(form) = self.add_calendar.as_mut() {
                    form.finding = false;
                    let found = found.and_then(|all| if all.is_empty() { Err("This server has no calendars of events for this user.".to_owned()) } else { Ok(all) });
                    form.found = Some(found.map(|all| all.into_iter().map(|c| (c, true)).collect()));
                    let new: Vec<beavermail_carddav::Found> = match &form.found {
                        Some(Ok(found)) => found.iter().filter(|(c, _)| !self.settings.calendars.iter().any(|a| a.url == c.url)).map(|(c, _)| c.clone()).collect(),
                        _ => Vec::new(),
                    };
                    if matches!(&form.found, Some(Ok(found)) if found.len() == 1) && new.len() == 1 {
                        self.calendar_action(calendars::CalendarAction::Added(new));
                    }
                }
            }
            Event::BooksFound(found) => {
                if let Some(form) = self.add_book.as_mut() {
                    form.finding = false;
                    // Ticked: the usual wish is the one address book there is, or all of them.
                    let found = found.and_then(|books| if books.is_empty() { Err("This server has no address books for this user.".to_owned()) } else { Ok(books) });
                    // On: the user's own address books; those the server makes (read-only) are off.
                    form.found = Some(found.map(|books| books.into_iter().map(|b| { let on = b.writable; (b, on) }).collect()));
                    // A single new one is the one meant: added at once, without a second step.
                    let new: Vec<beavermail_carddav::Found> = match &form.found {
                        Some(Ok(found)) => found.iter().filter(|(b, _)| !self.settings.address_books.iter().any(|a| a.url == b.url)).map(|(b, _)| b.clone()).collect(),
                        _ => Vec::new(),
                    };
                    if matches!(&form.found, Some(Ok(found)) if found.len() == 1) && new.len() == 1 {
                        self.book_action(books::BookAction::Add(new));
                    }
                }
            }
            Event::Contacts(Ok(contacts)) => self.contacts = Arc::new(contacts),
            Event::Contacts(Err(_)) => {} // the fields only miss their suggestions
            Event::Dictionary(code, result) => self.dictionaries.arrived(code, result),
            Event::AssistantModels(result) => {
                self.assistant.loading = false;
                self.assistant.models = Some(result);
            }
            Event::AssistantLog(result) => self.assistant.log = Some(result),
            Event::AssistantReady(prepared) if self.settings.assistant.trusted => self.assistant_send(prepared),
            Event::AssistantReady(prepared) => self.assistant.confirm = Some(prepared),
            Event::Assistant(purpose, result) => self.assistant_answer(purpose, result),
            Event::Unsubscribed(who, result) => match result {
                Ok(()) => self.notice = Some((format!("Unsubscribed from {who}. Mail already on its way may still arrive."), std::time::Instant::now())),
                Err(e) => self.error = Some(format!("Could not unsubscribe from {who}: {e}. Try the unsubscribe link in the message.")),
            },
            Event::DataFolder(plan) => {
                self.data_checking = false;
                self.data_move = plan;
            }
            Event::Saved(result) => match result {
                Ok(Some(text)) => {
                    self.notice = Some((text, std::time::Instant::now()));
                    self.attach_selected.clear();
                }
                Ok(None) => {}
                Err(e) => self.error = Some(e),
            },
            Event::Sent(id, result, copy_error) => {
                if let Some(e) = copy_error.as_ref().filter(|_| result.is_ok()) {
                    self.error = Some(format!("The message was sent, but its copy could not be saved to Sent: {e}"));
                }
                if let Some((serial, draft)) = self.outbox_sending.remove(&id) {
                    self.sent_from_outbox(serial, draft, result);
                } else if self.compose.as_ref().is_some_and(|c| c.id == id) {
                    match result {
                        Ok(()) => {
                            if let Some(sent) = self.compose.take() {
                                self.delete_draft(&sent);
                            }
                            self.notice = Some(("Message sent".into(), std::time::Instant::now()));
                        }
                        // No connection: the message waits in the Outbox instead of failing.
                        Err(MailError::Offline(_)) => {
                            if let Some(mut compose) = self.compose.take() {
                                compose.sending = false;
                                self.queue(compose, None);
                            }
                        }
                        Err(e) => {
                            if let Some(compose) = &mut self.compose {
                                compose.sending = false;
                                compose.error = Some(match compose.alias.as_str() {
                                    "" => e.to_string(),
                                    alias => format!("{e}. If the server does not let this account send as {alias}, allow it there first or choose another From"),
                                });
                            }
                        }
                    }
                }
            }
            _ => {} // answer for a folder or message that is no longer selected
        }
    }

    fn erase_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        if self.confirm_erase.is_empty() {
            return;
        }
        let count = self.confirm_erase.len();
        let (mut confirm, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("confirm_erase")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.8);
            ui.heading(if count == 1 { "Delete permanently?".to_owned() } else { format!("Delete {count} messages permanently?") });
            let what = if count == 1 { "This message" } else { "These messages" };
            let place = if self.confirm_erase.iter().all(|id| self.serial_of(*id) == Some(LOCAL_SERIAL)) { "this computer" } else { "the server" };
            ui.label(RichText::new(format!("{what} will be erased from {place} and cannot be recovered.")).color(t.text_dim));
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                let erase = egui::Button::new(RichText::new("Delete permanently").color(t.on_accent)).fill(t.danger);
                confirm = ui.add(erase).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if confirm {
            let ids = std::mem::take(&mut self.confirm_erase);
            if self.message.is_some_and(|id| ids.contains(&id)) {
                self.message = None;
                self.body = None;
                self.in_tab = false;
            }
            let action = if self.erase_full { Action::Purge } else { Action::Erase };
            ids.iter().for_each(|id| self.act(*id, action.clone()));
            self.picked.clear();
        }
        if confirm || cancel || modal.should_close() {
            self.confirm_erase.clear();
            self.erase_full = false;
        }
    }

    /// Erases the Spam folder (`serial`, `index`) on the server. Its messages are kept as spam
    /// examples first, so the checks do not forget what spam looks like.
    fn empty_folder(&mut self, serial: u64, index: usize) {
        let Some(view) = self.view(serial) else { return };
        let (Some(source), Some((folder, role))) = (view.source.clone(), view.mailboxes.get(index).map(|m| (m.name.clone(), m.role))) else { return };
        let account = view.account.key();
        // What was in Spam stays an example of spam for the checks.
        if role == Role::Junk {
            match self.archive.messages(&account, &folder) {
                Ok(messages) => self.keep_examples(&account, &messages, true),
                Err(e) => {
                    self.error = Some(format!("Could not read the Spam folder: {e}"));
                    return;
                }
            }
        }
        if self.selected == Some((serial, index)) {
            self.messages.clear();
        } else if self.unified && self.unified_role == role {
            // Every account's folder of this kind: only this account's messages go.
            let origin = &self.origin;
            self.messages.retain(|m| origin.get(&m.id) != Some(&serial));
        }
        self.tabs.retain(|t| t.serial != serial || t.role != role);
        if let Some(mailbox) = self.view_mut(serial).and_then(|v| v.mailboxes.get_mut(index)) {
            mailbox.total = 0;
            mailbox.unread = 0;
        }
        self.emptying.insert((serial, folder));
        self.spawn(async move { Event::Done(serial, index, None, source.empty(role).await.map(drop)) });
    }

    /// Confirms emptying Spam or Trash, of one account or of several: nothing in it can be brought back afterwards.
    fn empty_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        let targets = self.confirm_empty.clone();
        let Some(name) = targets.first().and_then(|&(serial, index)| emptied(self.view(serial)?.mailboxes.get(index)?.role)) else {
            self.confirm_empty.clear();
            return;
        };
        let count: usize = targets.iter().filter_map(|&(serial, index)| self.view(serial).and_then(|v| Some(self.archive.messages(&v.account.key(), &v.mailboxes.get(index)?.name).ok()?.len()))).sum();
        // The folders moved into the trash go with it, each with those inside it and their messages.
        let mut folders: Vec<(u64, String)> = Vec::new();
        let mut in_folders = 0;
        for &(serial, index) in &targets {
            if let Some(v) = self.view(serial)
                && let Some(trash) = v.mailboxes.get(index).filter(|m| m.role == Role::Trash)
            {
                let inside: Vec<&Mailbox> = v.mailboxes.iter().filter(|m| views::is_inside(&m.name, &trash.name, trash.delimiter)).collect();
                folders.extend(inside.iter().filter(|m| !inside.iter().any(|o| views::is_inside(&m.name, &o.name, trash.delimiter))).map(|m| (serial, m.name.clone())));
                in_folders += inside.iter().map(|m| m.total).sum::<u32>();
            }
        }
        let accounts: Vec<String> = targets.iter().filter_map(|&(serial, _)| Some(self.view(serial)?.account.address().to_owned())).collect();
        let (mut confirm, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("confirm_empty")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.8);
            let messages = format!("{} message{}", views::thousands(count as u32), if count == 1 { "" } else { "s" });
            ui.heading(match folders.len() {
                0 => format!("Delete {messages} in {name}?"),
                n => format!("Delete {messages} and {n} folder{} in {name}?", if n == 1 { "" } else { "s" }),
            });
            if accounts.len() > 1 {
                ui.add(egui::Label::new(RichText::new(format!("Of {}.", accounts.join(", "))).color(t.text_dim)).wrap());
            }
            let learn = if name == "Spam" { " The spam checks keep learning from them." } else { "" };
            let held = match in_folders {
                0 => String::new(),
                n => format!(" The folders hold {} message{} of their own.", views::thousands(n), if n == 1 { "" } else { "s" }),
            };
            let place = if targets.iter().all(|&(serial, _)| serial == LOCAL_SERIAL) { "this computer" } else { "the server" };
            ui.add(egui::Label::new(RichText::new(format!("They will be erased from {place} and cannot be recovered.{held}{learn}")).color(t.text_dim)).wrap());
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                let erase = egui::Button::new(RichText::new(format!("Empty {name}")).color(t.on_accent)).fill(t.danger);
                confirm = ui.add_enabled(count > 0 || !folders.is_empty(), erase).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if confirm {
            for &(serial, index) in &targets {
                if self.view(serial).and_then(|v| self.archive.messages(&v.account.key(), &v.mailboxes.get(index)?.name).ok()).is_some_and(|l| !l.is_empty()) {
                    self.empty_folder(serial, index);
                }
            }
            for (serial, folder) in folders {
                if let Some(source) = self.view(serial).and_then(|v| v.source.clone()) {
                    self.spawn(async move { Event::FolderDeleted(serial, folder.clone(), source.delete_folder(&folder).await) });
                }
            }
        }
        if confirm || cancel || modal.should_close() {
            self.confirm_empty.clear();
        }
    }

    /// Confirms moving everything held as suspicious to the server's Spam folder.
    fn spam_dialog(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        if !self.confirm_spam {
            return;
        }
        let ids: Vec<MessageId> = self.visible().iter().map(|m| m.id).collect();
        let (mut confirm, mut cancel) = (false, false);
        let modal = crate::views::modal(ctx, egui::Id::new("confirm_spam")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH * 0.8);
            ui.heading(format!("Move {} message{} to Spam?", ids.len(), if ids.len() == 1 { "" } else { "s" }));
            ui.label(RichText::new("Their senders are marked as spam, so their mail goes there from now on. Any message can be brought back from the Spam folder with Not spam.").color(t.text_dim));
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                confirm = views::primary_button(ui, t, "Move to Spam", true).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if confirm {
            self.move_to_spam(&ids);
        }
        if confirm || cancel || modal.should_close() {
            self.confirm_spam = false;
        }
    }

    /// Signs in to both servers as the form says, in the background, saving nothing; an edit with the
    /// password left empty tests the stored one.
    fn test_connection(&mut self, editing: Option<u64>) {
        let stored = editing.and_then(|serial| self.view(serial)).map(|v| v.account.clone());
        let work_offline = self.work_offline;
        let (archive, vault) = (self.archive.clone(), self.vault.clone());
        let Some(form) = (if editing.is_none() { self.form.as_mut() } else { self.account_edit.as_mut() }) else { return };
        if work_offline {
            form.error = Some("Go online to test the connection.".into());
            return;
        }
        let account = match form.build() {
            Ok(account) => account,
            Err(e) => return form.error = Some(e),
        };
        let passwords = (|| {
            let password = match (&stored, form.password.is_empty()) {
                (Some(old), true) => store::password(old)?,
                _ => form.password.clone(),
            };
            let smtp = match (account.smtp_user.is_some(), &stored, form.smtp_password.is_empty()) {
                (false, ..) => password.clone(),
                (true, _, false) => form.smtp_password.clone(),
                (true, Some(old), true) if old.smtp_user.is_some() => store::smtp_password(old)?,
                (true, ..) => return Err("enter the password for the outgoing server".to_owned()),
            };
            Ok((password, smtp))
        })();
        let (password, smtp_password) = match passwords {
            Ok(both) => both,
            Err(e) => return form.error = Some(e),
        };
        form.error = None;
        let tested = (account.clone(), form.password.clone(), form.smtp_password.clone());
        form.check = Some(Check { tested: tested.clone(), answers: None });
        let (imap, smtp) = (ImapSource::new(&account, password, archive, vault), SmtpSender::new(&account, smtp_password));
        self.spawn(async move {
            let said = |result: Result<(), MailError>| {
                result.map_err(|e| match e {
                    MailError::Auth(why) => format!("the server refused the sign-in: {why}"),
                    MailError::Offline(why) | MailError::Backend(why) => why,
                    e => e.to_string(),
                })
            };
            let imap = said(imap.check().await);
            Event::Checked(editing, Box::new(tested), imap, said(smtp.check().await))
        });
    }

    /// The Add account dialog; an existing account is changed on its page in Settings.
    fn account_form(&mut self, ctx: &egui::Context) {
        let Some(mut form) = self.form.take() else { return };
        let t = theme::Tokens::get(ctx);
        let (mut submit, mut cancel) = (false, false);
        let mut test = false;
        let ready = form.ready();
        let modal = crate::views::modal(ctx, egui::Id::new("add_account")).show(ctx, |ui| {
            ui.set_width(FORM_WIDTH);
            ui.heading("Add account");
            ui.label(RichText::new("Connect an existing mailbox over IMAP and SMTP.").color(t.text_dim));
            ui.add_space(8.0);
            // Scrolls on a short window, so the buttons below stay in reach.
            egui::ScrollArea::vertical().max_height((ctx.content_rect().height() - 240.0).max(160.0)).show(ui, |ui| {
                form_grid(ui, "account_form", |ui| {
                    ui.label("Your name");
                    let name = ui.add(field(&mut form.name).hint_text("What recipients see beside your address"));
                    if std::mem::take(&mut form.focus_first) {
                        name.request_focus();
                    }
                    ui.end_row();
                    ui.label("Email");
                    ui.add(field(&mut form.email).hint_text("Address mail is sent from"));
                    ui.end_row();
                    login_rows(ui, &mut form);
                });
                server_sections(ui, &t, &mut form);
                ui.add_space(8.0);
                test = check_rows(ui, &t, &form);
            });
            if let Some(error) = &form.error {
                ui.add_space(8.0);
                ui.colored_label(t.danger, error);
            }
            ui.add_space(12.0);
            // A fixed-height row: a bare right-to-left layout would claim the rest of the window.
            ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
                let add = egui::Button::new(RichText::new("Add account").color(t.on_accent)).fill(t.accent);
                let add = ui.add_enabled(ready, add).on_disabled_hover_text("User, password and IMAP server are required");
                submit = add.clicked() || (ready && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                cancel = ui.button("Cancel").clicked();
            });
        });
        let mut open = !(cancel || modal.should_close());
        if test && open {
            self.form = Some(form);
            self.test_connection(None);
            return;
        }
        if submit {
            match self.save_account(&form) {
                Ok(serial) => {
                    open = false;
                    if self.show_settings {
                        self.settings_page = SettingsPage::Account(serial);
                    }
                }
                Err(e) => form.error = Some(e),
            }
        }
        if open {
            self.form = Some(form);
        }
    }
}

impl BeaverApp {
    /// The slim bar at the bottom: what the app is doing with the server and how stored mail is protected.
    fn status_bar(&mut self, ui: &mut egui::Ui, t: &theme::Tokens) {
        use std::sync::atomic::Ordering::Relaxed;
        let (mut total, mut done, mut running) = (0u32, 0u32, false);
        let mut activity = String::new();
        for view in &self.accounts {
            total += view.progress.total.load(Relaxed);
            done += view.progress.done.load(Relaxed);
            running |= view.progress.running.load(Relaxed);
            if activity.is_empty() {
                activity = view.progress.activity();
            }
        }
        let locked = self.vault.is_locked();
        let mode = self.vault.mode();
        let dim = |text: String| RichText::new(text).size(13.0).color(t.text_dim);
        let mut toggle_pause = false;
        let (mut go_online, mut go_offline) = (false, false);
        let frame = egui::Frame::new().fill(t.bg).inner_margin(egui::Margin::symmetric(14, 5));
        egui::Panel::bottom("status").frame(frame).show(ui, |ui| {
            ui.horizontal(|ui| {
                if self.work_offline {
                    let mut waiting = String::new();
                    if !self.outbox.is_empty() {
                        waiting += &format!("  ·  {} waiting to be sent", views::thousands(self.outbox.len() as u32));
                    }
                    if !self.offline_changes.is_empty() {
                        let n = self.offline_changes.len();
                        waiting += &format!("  ·  {n} change{} waiting", if n == 1 { "" } else { "s" });
                    }
                    ui.label(RichText::new(format!("Working offline{waiting}")).size(13.0).color(t.text));
                    go_online = ui.small_button("Go online").clicked();
                } else if locked {
                    ui.label(RichText::new("Stored mail is locked. Downloads wait for the passphrase.").size(13.0).color(t.danger));
                } else if running && total > 0 && done < total {
                    ui.label(dim(if activity == beavermail_imap::READING { activity.clone() } else { "Downloading mail".to_owned() }));
                    let fraction = done as f32 / total as f32;
                    ui.add(egui::ProgressBar::new(fraction).desired_width(220.0).desired_height(8.0).corner_radius(4.0).fill(t.accent));
                    ui.label(dim(format!("{done} of {total}")));
                    let label = if self.downloads_paused { "Resume" } else { "Pause" };
                    if ui.small_button(label).clicked() {
                        toggle_pause = true;
                    }
                    if self.downloads_paused {
                        ui.label(dim("Paused".to_owned()));
                    }
                } else if running || self.syncing > 0 {
                    views::slow_spinner(ui, 12.0);
                    ui.label(dim(if activity.is_empty() { "Syncing…".to_owned() } else { format!("{activity}…") }));
                } else if self.accounts.iter().any(|v| v.offline.is_some()) {
                    let names: Vec<&str> = self.accounts.iter().filter(|v| v.offline.is_some()).map(|v| v.account.address()).collect();
                    let why: Vec<String> = self.accounts.iter().filter_map(|v| Some(format!("{}: {}", v.account.address(), v.offline.as_ref()?))).collect();
                    let who = if names.len() == self.accounts.len() { String::new() } else { format!(" ({})", names.join(", ")) };
                    let mut waiting = String::new();
                    if !self.outbox.is_empty() {
                        waiting += &format!("  ·  {} waiting to be sent", views::thousands(self.outbox.len() as u32));
                    }
                    if !self.offline_changes.is_empty() {
                        let n = self.offline_changes.len();
                        waiting += &format!("  ·  {n} change{} waiting", if n == 1 { "" } else { "s" });
                    }
                    ui.label(dim(format!("Offline{who}: showing mail stored on this computer{waiting}"))).on_hover_text(why.join("\n"));
                } else if !self.outbox.is_empty() {
                    ui.label(dim(format!("{} message{} in the Outbox", views::thousands(self.outbox.len() as u32), if self.outbox.len() == 1 { "" } else { "s" })));
                } else if let Some(next) = self.scheduled.iter().filter_map(|(_, d)| d.send_at).min() {
                    let n = self.scheduled.len();
                    ui.label(dim(format!("{n} message{} scheduled, the next {}", if n == 1 { "" } else { "s" }, compose::when_text(next))));
                } else if let Some(why) = &self.draft_error {
                    ui.label(RichText::new(format!("Draft not saved on the server: {why}")).size(13.0).color(t.danger));
                } else {
                    ui.label(dim("Up to date".to_owned()));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let protection = match (locked, mode) {
                        (true, _) => "Locked",
                        (_, Mode::Off) => "Mail on this computer is not encrypted",
                        (_, Mode::System) => "Mail on this computer is encrypted",
                        (_, Mode::Passphrase) => "Mail on this computer is encrypted with your passphrase",
                    };
                    ui.label(dim(protection.to_owned()));
                    if !self.work_offline {
                        ui.add_space(12.0);
                        let link = egui::Button::new(dim("Work offline".to_owned())).frame(false);
                        go_offline = ui.add(link).on_hover_text("Stop using the network: sending and changes wait until you go online").clicked();
                    }
                });
            });
        });
        if go_online || go_offline {
            self.set_work_offline(go_offline);
        }
        if toggle_pause {
            self.downloads_paused = !self.downloads_paused;
            for view in &self.accounts {
                view.progress.paused.store(self.downloads_paused, Relaxed);
            }
        }
        if running {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(300));
        }
    }

    /// The short-lived message at the bottom centre, over the content so nothing moves: Undo while an
    /// action waits for the server, else a notice ("Message sent").
    fn toast(&mut self, ctx: &egui::Context, t: &theme::Tokens) {
        const NOTICE_SECS: f32 = 4.0;
        let mut undo = false;
        let show = |ctx: &egui::Context, add: &mut dyn FnMut(&mut egui::Ui)| {
            egui::Area::new(egui::Id::new("toast"))
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -TOAST_LIFT))
                .interactable(true)
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).inner_margin(egui::Margin::symmetric(16, 8)).show(ui, |ui| ui.horizontal(|ui| add(ui)));
                });
        };
        if let Some(pending) = &self.pending {
            let left = pending.until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                self.send_pending();
            } else {
                ctx.request_repaint_after(left);
                let (text, keys) = (pending.text.clone(), Command::Undo.keys(ctx));
                show(ctx, &mut |ui| {
                    ui.label(RichText::new(&text).color(t.text));
                    ui.add_space(8.0);
                    undo = ui.button("Undo").clicked();
                    ui.label(RichText::new(&keys).size(12.5).color(t.text_dim));
                });
                if undo {
                    self.undo();
                }
                return; // the notice waits: one at a time
            }
        }
        if let Some((_, since, text)) = &self.task_deleting {
            let left = std::time::Duration::from_secs(5).saturating_sub(since.elapsed());
            if left.is_zero() {
                self.finish_task_delete();
            } else {
                ctx.request_repaint_after(left);
                let text = text.clone();
                show(ctx, &mut |ui| {
                    ui.label(RichText::new(&text).color(t.text));
                    ui.add_space(8.0);
                    undo = ui.button("Undo").clicked();
                });
                if undo {
                    self.task_deleting = None;
                    self.calendar_version += 1;
                }
                return;
            }
        }
        if let Some((text, since)) = self.notice.clone() {
            let left = NOTICE_SECS - since.elapsed().as_secs_f32();
            if left <= 0.0 {
                self.notice = None;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_secs_f32(left));
                show(ctx, &mut |ui| {
                    ui.label(RichText::new(&text).color(t.text));
                });
            }
        }
    }

    fn error_banner(&mut self, ui: &mut egui::Ui, t: &theme::Tokens) {
        let Some(error) = self.error.clone() else { return };
        let banner = egui::Frame::new().fill(t.danger.gamma_multiply(0.14)).inner_margin(egui::Margin::symmetric(16, 10));
        egui::Panel::top("error").frame(banner).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.colored_label(t.danger, error);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Dismiss").clicked() {
                        self.error = None;
                        self.full_trash.clear();
                    }
                    if !self.full_trash.is_empty() && ui.button(RichText::new("Delete permanently…").color(t.danger)).clicked() {
                        self.confirm_erase = std::mem::take(&mut self.full_trash);
                        self.erase_full = true;
                        self.error = None;
                    }
                });
            });
        });
    }

    /// The rail at the window's left edge: Mail and Contacts, each a part of the app of its own.
    fn rail(&mut self, ui: &mut egui::Ui, t: &theme::Tokens) {
        let frame = egui::Frame::new().fill(t.bg).inner_margin(egui::Margin::symmetric(8, 12));
        egui::Panel::left("rail").frame(frame).resizable(false).exact_size(theme::CONTROL_H + 12.0).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            // Settings at the bottom, for every part of the app; the parts from the top.
            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                if icons::button(ui, t, Icon::Settings, &Command::Settings.tip(ui.ctx()), true, self.show_settings).clicked() {
                    self.run(Command::Settings);
                }
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    let due = self.tasks_due_today();
                    for section in [Section::Mail, Section::Calendar, Section::Tasks, Section::Attachments, Section::Contacts] {
                        let (icon, name, command) = section.label();
                        let on = self.section == section;
                        let name = if section == Section::Tasks && due > 0 { format!("Tasks: {due} due today or overdue") } else { name.to_owned() };
                        let name = name.as_str();
                        let button = icons::button(ui, t, icon, &format!("{name} ({})", command.keys(ui.ctx())), true, on);
                        if section == Section::Tasks {
                            tasks::badge(ui, t, button.rect, due);
                        }
                        button.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, on, name));
                        // Mail from a message tab goes back to the mail's tab.
                        if button.clicked() && (!on || self.current_tab() != BarTab::Mail && section == Section::Mail) {
                            self.run(command);
                        }
                    }
                });
            });
        });
    }

    /// The Contacts section: the address book on the left, the card of the one picked beside it.
    fn contacts_view(&mut self, ui: &mut egui::Ui, t: &theme::Tokens) {
        let archive = self.archive.clone();
        if self.address_book.is_none() {
            self.contact_photos.clear();
        }
        let book = self.address_book.get_or_insert_with(|| people(&archive)).clone();
        let open = self.contact_pane.as_ref().map(|c| (c.book_card, c.data.address.clone()));
        let mut pick: Option<i64> = None;
        let mut book_action = None;
        let mut counts: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
        for Person::Card(c, _) in book.iter() {
            *counts.entry(c.book.clone()).or_default() += 1;
        }
        // Laid out as Mail: the sources on the left (main action on top, "Add …" at the bottom), the
        // list in the middle, the open card on the right.
        let frame = egui::Frame::new().fill(t.bg).inner_margin(egui::Margin::same(12));
        egui::Panel::left("contact_books").frame(frame).default_size(260.0).size_range(210.0..=340.0).show(ui, |ui| {
            if views::primary_wide(ui, t, Icon::Plus, "New contact", None).on_hover_text("Add someone by their address").clicked()
                && self.contact_pane.as_mut().is_none_or(|c| c.leave(card::Leave::NewContact))
            {
                self.new_contact = Some((String::new(), String::new()));
            }
            ui.add_space(8.0);
            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                let add = egui::Button::image_and_text(Icon::Plus.image(icons::SIZE, t.text_dim), "Add address book");
                if ui.add_sized([ui.available_width(), theme::CONTROL_H], add).on_hover_text("Sync contacts with Fastmail, Nextcloud, iCloud or another CardDAV server").clicked() {
                    book_action = Some(books::BookAction::Open);
                }
                ui.add_space(4.0);
                let import = egui::Button::image_and_text(Icon::Download.image(icons::SIZE, t.text_dim), "Import contacts…");
                if ui.add_sized([ui.available_width(), theme::CONTROL_H], import).on_hover_text("From a vCard (.vcf) or CSV file another app exported").clicked() {
                    book_action = Some(books::BookAction::Import(None));
                }
                ui.add_space(4.0);
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        theme::dense(ui, self.settings.density);
                        if let Some(action) = books::section(ui, t, &self.settings.address_books, &self.contacts_syncing, self.contacts_shown.as_deref(), &counts, book.len() as u32, &self.settings.folded) {
                            book_action = Some(action);
                        }
                    });
                });
            });
        });
        let mut action = None;
        let mut action_on_row: Option<(i64, card::CardAction)> = None;
        let targets: std::collections::HashMap<String, Vec<(String, String)>> = self.settings.address_books.iter().map(|b| (b.url.clone(), self.card_targets(&b.url))).collect();
        let frame = egui::Frame::new().fill(t.surface).inner_margin(egui::Margin::same(28));
        egui::Panel::right("contact_card").frame(frame).default_size(470.0).size_range(360.0..=900.0).show(ui, |ui| match self.contact_pane.as_mut() {
            Some(card) => {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    action = card::body(ui, t, card, false);
                });
            }
            None => {
                views::empty_state(ui, t, "No contact open", "Pick someone in the list to see their card, notes and conversations.", None);
            }
        });
        let frame = egui::Frame::new().fill(t.surface);
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                let width = ui.available_width() - 12.0;
                ui.add(sized_field(&mut self.contact_query, width).hint_text("Search contacts"));
            });
            ui.add_space(6.0);
            let shown = self.contacts_shown.as_deref();
            let in_view = |p: &&Person| shown.is_none_or(|url| matches!(p, Person::Card(c, _) if c.book == url));
            let query = self.contact_query.trim();
            let found: Vec<&Person> = book.iter().filter(in_view).filter(|p| query.is_empty() || p.matches(query)).collect();
            if found.is_empty() {
                let (title, about) = match (book.iter().any(|p| in_view(&p)), shown.is_some()) {
                    (true, _) => ("No contact matches", "Try another name, address or number."),
                    (false, true) => ("No contacts here yet", "Add one with New contact while this address book is selected."),
                    (false, false) => ("No contacts yet", "Add one with New contact, save a sender from their card, or add an address book."),
                };
                views::empty_state(ui, t, title, about, None);
                return;
            }
            egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, views::PERSON_ROW_H, found.len(), |ui, rows| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for person in &found[rows] {
                    // In one address book, where they are goes without saying: only the others are named.
                    let (name, line) = person.lines(&self.settings.address_books, shown.is_none());
                    let (key, here) = match person {
                        Person::Card(c, _) => (c.id, open.as_ref().is_some_and(|(card, _)| *card == Some(c.id))),
                    };
                    let photo = match person {
                        // Twice the size drawn, for sharp edges on a high-density screen.
                        Person::Card(c, _) => self.contact_photos.entry(c.id).or_insert_with(|| beavermail_carddav::vcard::details(&c.vcard).photo.and_then(|bytes| card::texture(ui.ctx(), &bytes, 72))).as_ref(),
                    };
                    let row = views::person_row(ui, t, &name, &line, photo, here);
                    if row.clicked() && !here {
                        pick = Some(key);
                    }
                    let Person::Card(c, _) = person;
                    let read_only = self.settings.address_books.iter().any(|b| b.url == c.book && b.read_only);
                    row.dnd_set_drag_payload(books::DraggedCard { id: c.id, name: name.clone(), book: c.book.clone(), read_only });
                    views::context_menu(&row, |ui| {
                        if let Some(chosen) = card::book_menus(ui, targets.get(&c.book).map_or(&[][..], Vec::as_slice), !read_only) {
                            action_on_row = Some((c.id, chosen));
                        }
                    });
                }
            });
        });
        if let Some(action) = book_action {
            self.book_action(action);
        }
        // The contact being dragged follows the pointer.
        if let (Some(dragged), Some(at)) = (egui::DragAndDrop::payload::<books::DraggedCard>(ui.ctx()), ui.ctx().pointer_interact_pos()) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            let verb = if dragged.read_only { "Copy" } else { "Move" };
            egui::Area::new(egui::Id::new("dragged_card")).order(egui::Order::Tooltip).fixed_pos(at + vec2(14.0, 10.0)).interactable(false).show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| ui.label(format!("{verb} {}", dragged.name)));
            });
        }
        // Another contact picked while one is edited: asked first when it has changes.
        if let Some(id) = pick
            && self.contact_pane.as_mut().is_none_or(|c| c.leave(card::Leave::Open(id)))
        {
            self.contact_pane = self.load_book_card(id);
        }
        match action_on_row {
            Some((id, card::CardAction::MoveTo(url))) => self.put_card_in(id, &url, true),
            Some((id, card::CardAction::CopyTo(url))) => self.put_card_in(id, &url, false),
            _ => {}
        }
        if let Some(action) = action {
            self.card_action(action, true);
        }
    }

    /// The Attachments section: every file of the downloaded mail.
    fn attachments_section(&mut self, ui: &mut egui::Ui, t: &theme::Tokens) {
        use std::sync::atomic::Ordering::Relaxed;
        // While mail is downloaded or read, its files arrive: the list is read again every 2 s, and once at the end.
        let working: Vec<_> = self.accounts.iter().chain(self.here.as_ref()).filter(|v| v.progress.running.load(Relaxed)).map(|v| (v.progress.done.load(Relaxed), v.progress.total.load(Relaxed))).collect();
        let progress = (!working.is_empty()).then(|| working.iter().fold((0, 0), |(d, t), (done, total)| (d + done, t + total)));
        let stale = self.library.read_at.is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(2));
        if self.library.files.is_none() || (stale && (progress.is_some() || self.library.working)) {
            let files = self.archive.library().unwrap_or_else(|e| {
                self.error = Some(format!("Could not list the attachments: {e}"));
                Vec::new()
            });
            self.library.files = Some(files);
            self.library.read_at = Some(std::time::Instant::now());
            self.library.working = progress.is_some();
        }
        if progress.is_some() {
            ui.ctx().request_repaint_after(std::time::Duration::from_secs(2));
        }
        let mut accounts: Vec<(String, String)> = self.accounts.iter().map(|v| (v.account.key(), v.account.address().to_owned())).collect();
        if let Some(here) = &self.here {
            accounts.push((here.account.key(), "On this computer".to_owned()));
        }
        for action in library::section(ui, t, &mut self.library, &accounts, progress, self.settings.density) {
            self.library_action(action);
        }
    }

    fn library_action(&mut self, action: library::Action) {
        use library::Action as A;
        match action {
            A::Open((id, index)) => match self.library.file((id, index)).map(|f| f.file.name.clone()) {
                Some(name) if attachments::is_risky(&name) => self.confirm_open = Some((id, index, name)),
                Some(_) => self.fetch_attachment(id, index),
                None => {}
            },
            A::Save((id, index)) => self.save_attachments(id, vec![index]),
            A::GoTo((id, _)) => match self.archive.hit(id).ok().flatten() {
                Some((key, hit)) => {
                    let Some(serial) = self.accounts.iter().chain(self.here.as_ref()).find(|v| v.account.key() == key).map(|v| v.serial) else { return };
                    self.open_from(Section::Attachments, serial, &hit);
                }
                None => self.error = Some("The message of this file is no longer on this computer.".into()),
            },
            A::Load(key) => {
                let Some(source) = self.serial_of(key.0).and_then(|s| self.view(s)?.source.clone()) else { return };
                self.library.thumbs.insert(key, library::Thumb::Loading);
                self.spawn(async move {
                    let picture = source.attachment(key.0, key.1).await.ok().and_then(|(_, bytes)| {
                        let picture = image::load_from_memory(&bytes).ok()?.thumbnail(library::THUMB_SIDE, library::THUMB_SIDE).to_rgba8();
                        Some(egui::ColorImage::from_rgba_unmultiplied([picture.width() as usize, picture.height() as usize], picture.as_raw()))
                    });
                    Event::Thumb(key, picture)
                });
            }
        }
    }

    /// Accounts and their folders. Returns (folder chosen, account to remove, account to edit, add-account clicked).
    fn sidebar(&mut self, ui: &mut egui::Ui, t: &theme::Tokens) -> SidebarOutcome {
        let (mut chosen, mut removed, mut edit, mut add, mut suspicious, mut recheck, mut empty) = (None, None, None, false, None, None, None);
        let mut folders = None;
        let (mut all, mut local, mut all_suspicious, mut all_role) = (false, None, false, None);
        let (mut recheck_all, mut empty_all) = (false, None);
        // Kept until the folder's row is drawn: an account unfolding shows it a frame later.
        let (reveal, mut revealed) = (self.reveal_folder, false);
        let mut fold = None;
        let mut dropped = None;
        let mut new_inside = None;
        let (mut rename, mut delete) = (None, None);
        let mut label = None;
        let mut saved = None;
        // shortcut: only the Inboxes being shown have verdicts; the others keep the count of their last
        // check (All inboxes, shown at start, checks every one). Checking every account in the background
        // during sync would keep them all current.
        let mut held_now: std::collections::HashMap<u64, (u32, u32)> = std::collections::HashMap::new();
        // From the messages listed, as the list itself, so the count and the list never disagree; an
        // Inbox checked here with nothing held any more counts zero, not its last count.
        let checked: std::collections::HashSet<u64> = self.screening.keys().filter_map(|id| self.origin.get(id).copied()).collect();
        for (serial, _) in self.shown().into_iter().filter(|(s, _)| self.holding() && checked.contains(s)) {
            held_now.insert(serial, (0, 0));
        }
        for m in &self.messages {
            if let (Some(serial), Some(screened)) = (self.origin.get(&m.id), self.screening.get(&m.id)) {
                let held = u32::from(screened.place == screen::Place::Spam);
                let count = held_now.entry(*serial).or_default();
                *count = (count.0 + held, count.1 + held * u32::from(m.unread));
            }
        }
        self.held_counts.extend(held_now);
        let held_of = self.held_counts.clone();
        // The server counts held mail as unread in the Inbox; here it is counted under Suspicious instead.
        let hold = self.settings.hold_suspicious;
        let inbox_unread = |serial: u64, m: &Mailbox| if hold { m.unread.saturating_sub(held_of.get(&serial).map_or(0, |h| h.1)) } else { m.unread };
        let frame = egui::Frame::new().fill(t.bg).inner_margin(egui::Margin::same(12));
        egui::Panel::left("accounts").frame(frame).default_size(260.0).size_range(210.0..=340.0).show(ui, |ui| {
            let can_send = !self.senders().is_empty();
            let why = if can_send { None } else { Some("Add an account to send mail") };
            if views::primary_wide(ui, t, Icon::Pencil, "New email", why).on_hover_text(Command::NewMessage.tip(ui.ctx())).clicked() && can_send {
                self.new_message();
            }
            ui.add_space(8.0);
            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                add = ui.add_sized([ui.available_width(), theme::CONTROL_H], egui::Button::image_and_text(Icon::Plus.image(icons::SIZE, t.text_dim), "Add account")).clicked();
                ui.add_space(4.0);
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        theme::dense(ui, self.settings.density);
                        // A saved search or a label is shown: its row is the one marked, not the folder under it.
                        let query = self.query.trim();
                        let elsewhere = self.searching()
                            && (self.settings.saved_searches.iter().any(|s| s.query.trim() == query) || theme::labels().iter().any(|(_, name, _)| search_form::quoted(&format!("label:{name}")) == query));
                        if self.accounts.len() >= 2 {
                            let unread = self.accounts.iter().filter_map(|v| Some(inbox_unread(v.serial, v.mailboxes.iter().find(|m| m.role == Role::Inbox)?))).sum();
                            let inboxes = self.unified && self.unified_role == Role::Inbox && !elsewhere;
                            // The menus of every account's folders: the one of an account's own, for all of them at once.
                            // Its (account, folder) answer stands for every account here.
                            let mut inbox_menu = |ui: &mut egui::Ui| {
                                let mut asked = None;
                                folder_menu(ui, Role::Inbox, (0, 0, 0), self.settings.hold_suspicious, &mut asked, &mut None, (0, 0));
                                recheck_all |= asked.is_some();
                            };
                            let row = views::folder_row(ui, t, "All inboxes", Role::Inbox, unread, 0, inboxes && !self.show_suspicious).on_hover_text("The Inbox of every account, newest first");
                            all = row.clicked();
                            views::context_menu(&row, &mut inbox_menu);
                            if self.settings.hold_suspicious {
                                let held = self.accounts.iter().filter_map(|v| held_of.get(&v.serial)).map(|h| h.0).sum();
                                let row = views::suspicious_row(ui, t, held, inboxes && self.show_suspicious).on_hover_text("Mail from new senders that failed a check, every account's, held apart from the Inboxes");
                                all_suspicious = row.clicked();
                                views::context_menu(&row, &mut inbox_menu);
                            }
                            // The other folders of every account together, as a client with one inbox per account lists them.
                            for role in [Role::Drafts, Role::Sent, Role::Archive, Role::Junk, Role::Trash] {
                                let title = role_title(role);
                                let folders = || self.accounts.iter().filter_map(move |v| Some((v, v.mailboxes.iter().find(|m| m.role == role)?)));
                                let unread = if matches!(role, Role::Drafts | Role::Sent) { 0 } else { folders().map(|(_, m)| m.unread).sum() };
                                let row = views::folder_row(ui, t, title, role, unread, 0, self.unified && self.unified_role == role && !elsewhere).on_hover_text(format!("The {title} folder of every account, newest first"));
                                if row.clicked() {
                                    all_role = Some(role);
                                }
                                if emptied(role).is_some() {
                                    views::context_menu(&row, |ui| {
                                        let listed = folders().map(|(v, m)| self.archive.messages(&v.account.key(), &m.name).map_or(0, |l| l.len())).sum();
                                        let mut asked = None;
                                        folder_menu(ui, role, (listed, folders().map(|(_, m)| m.total).sum(), 0), self.settings.hold_suspicious, &mut None, &mut asked, (0, 0));
                                        if asked.is_some() {
                                            empty_all = Some(role);
                                        }
                                    });
                                }
                            }
                        }
                        if self.accounts.len() >= 2 {
                            ui.add_space(8.0);
                        }
                        // Views across every account, above each account's folders: saved searches, then labels.
                        if !self.accounts.is_empty() {
                            if !self.settings.saved_searches.is_empty() {
                                ui.add_space(12.0);
                                ui.label(RichText::new("SAVED SEARCHES").size(12.0).color(t.text_dim));
                            }
                            for (i, search) in self.settings.saved_searches.iter().enumerate() {
                                let shown = self.searching() && self.query.trim() == search.query.trim();
                                let row = views::saved_search_row(ui, t, &search.name, shown).on_hover_text(&search.query);
                                if row.clicked() {
                                    saved = Some(SavedAction::Open(i));
                                }
                                views::context_menu(&row, |ui| {
                                    if ui.button("Rename…").clicked() {
                                        saved = Some(SavedAction::Rename(i));
                                        ui.close();
                                    }
                                    if ui.button("Delete").clicked() {
                                        saved = Some(SavedAction::Delete(i));
                                        ui.close();
                                    }
                                });
                            }
                            ui.add_space(12.0);
                            ui.label(RichText::new("LABELS").size(12.0).color(t.text_dim));
                            for (_, name, color) in theme::labels() {
                                let query = search_form::quoted(&format!("label:{name}"));
                                let shown = self.searching() && self.query.trim() == query;
                                if views::label_row(ui, t, &name, color, shown).on_hover_text("Its mail in every folder of every account").clicked() {
                                    label = Some(query);
                                }
                            }
                            ui.add_space(12.0);
                        }
                        // What is only on this computer, apart from the servers' folders; a place shows while it holds something.
                        let places = [
                            (Local::Drafts, "Drafts", Icon::Drafts, "Drafts not on the server yet, every account's: they go to its Drafts folder when it can be reached"),
                            (Local::Outbox, "Outbox", Icon::Send, "Messages sent without a connection, every account's: they go when the server can be reached"),
                            (Local::Scheduled, "Scheduled", Icon::Calendar, "Messages to send later, every account's"),
                        ];
                        let show_places = |ui: &mut egui::Ui, local: &mut Option<Local>| {
                            for (place, title, icon, tip) in places {
                                let count = self.kept(place).len();
                                if count > 0 && views::icon_row(ui, t, title, icon, count as u32, self.local == Some(place) && !elsewhere).on_hover_text(tip).clicked() {
                                    *local = Some(place);
                                }
                            }
                        };
                        ui.label(RichText::new("ON THIS COMPUTER").size(12.0).color(t.text_dim));
                        if self.here.is_none() {
                            show_places(ui, &mut local);
                        }
                        // The folders on this computer come first, drawn as an account's; the accounts follow.
                        let first = usize::from(self.here.is_some());
                        if first == 0 || self.accounts.is_empty() {
                            ui.add_space(8.0);
                            ui.label(RichText::new("ACCOUNTS").size(12.0).color(t.text_dim));
                        }
                        for (at, view) in self.here.iter().chain(&self.accounts).enumerate() {
                            let on_computer = view.serial == LOCAL_SERIAL;
                            if at == first && first > 0 {
                                ui.add_space(8.0);
                                ui.label(RichText::new("ACCOUNTS").size(12.0).color(t.text_dim));
                            }
                            // The colour that marks this account's mail in All inboxes.
                            let mut title = egui::text::LayoutJob::default();
                            if self.accounts.len() >= 2 && !on_computer {
                                title.append("● ", 0.0, egui::TextFormat::simple(egui::FontId::proportional(13.0), theme::account_color(at - first)));
                            }
                            title.append(view.account.address(), 0.0, egui::TextFormat::simple(egui::FontId::proportional(15.0), t.text));
                            // Seen with the account folded too: why its mail is not coming.
                            let small = |color| egui::TextFormat::simple(egui::FontId::proportional(12.5), color);
                            if view.error.is_some() {
                                title.append("not connected", 8.0, small(t.danger));
                            }
                            let mut body = |ui: &mut egui::Ui| {
                                    if let Some(error) = &view.error {
                                        ui.add(egui::Label::new(RichText::new(error).size(13.0).color(t.danger)).wrap());
                                    } else if view.mailboxes.is_empty() && view.offline.is_none() && view.source.is_some() && !self.work_offline {
                                        // The server's list has not come yet, and none is stored from before.
                                        ui.horizontal(|ui| {
                                            ui.add(egui::Spinner::new().size(12.0));
                                            ui.label(RichText::new("Loading folders…").size(13.0).color(t.text_dim));
                                        });
                                    }
                                    // Suspicious is a row of its own after the Inbox and its subfolders, not one of them.
                                    let mut rows: Vec<(usize, usize, bool)> = views::folder_tree(&view.mailboxes).into_iter().map(|(i, depth)| (i, depth, false)).collect();
                                    if self.settings.hold_suspicious && !on_computer && let Some(inbox) = rows.iter().position(|&(i, ..)| view.mailboxes[i].role == Role::Inbox) {
                                        let after = rows[inbox + 1..].iter().position(|&(_, depth, _)| depth <= rows[inbox].1).map_or(rows.len(), |n| inbox + 1 + n);
                                        rows.insert(after, (rows[inbox].0, rows[inbox].1, true));
                                    }
                                    // A folded folder hides those inside it and counts their unread mail in its own.
                                    let open_key = |name: &str| folder_open_key(&view.account.key(), name);
                                    let mut hide_below: Option<usize> = None;
                                    let mut visible = Vec::with_capacity(rows.len());
                                    for (at, &(i, depth, held)) in rows.iter().enumerate() {
                                        if hide_below.is_some_and(|d| depth > d) {
                                            continue;
                                        }
                                        hide_below = None;
                                        let inside: Vec<usize> = rows[at + 1..].iter().take_while(|&&(_, d, _)| d > depth).map(|&(j, ..)| j).collect();
                                        let has_kids = !held && !inside.is_empty();
                                        let folded = has_kids && !self.settings.folded.contains(&open_key(&view.mailboxes[i].name));
                                        if folded {
                                            hide_below = Some(depth);
                                        }
                                        let hidden_unread: u32 = if folded { inside.iter().map(|&j| view.mailboxes[j].unread).sum() } else { 0 };
                                        visible.push((i, depth, held, has_kids.then_some(folded), hidden_unread));
                                    }
                                    for (i, depth, held, folding, hidden_unread) in visible {
                                        let mailbox = &view.mailboxes[i];
                                        let title = views::folder_title(&mailbox.name, mailbox.role, mailbox.delimiter);
                                        let here = self.selected == Some((view.serial, i));
                                        let holding = self.settings.hold_suspicious && !on_computer && mailbox.role == Role::Inbox;
                                        if held {
                                            let count = held_of.get(&view.serial).map_or(0, |h| h.0);
                                            let row = indented(ui, depth, |ui| views::suspicious_row(ui, t, count, here && self.show_suspicious && !elsewhere)).on_hover_text("Mail from new senders that failed a check, held apart from the Inbox");
                                            if row.clicked() {
                                                suspicious = Some((view.serial, i));
                                            }
                                            views::context_menu(&row, |ui| folder_menu(ui, mailbox.role, (0, mailbox.total, 0), true, &mut recheck, &mut empty, (view.serial, i)));
                                            continue;
                                        }
                                        let tip = format!("{} message{}  ·  {} unread", views::thousands(mailbox.total), if mailbox.total == 1 { "" } else { "s" }, views::thousands(mailbox.unread));
                                        let unread = if mailbox.role == Role::Inbox { inbox_unread(view.serial, mailbox) } else { mailbox.unread };
                                        let selected = here && !elsewhere && !(holding && self.show_suspicious);
                                        let row = indented(ui, depth, |ui| views::folder_row(ui, t, &title, mailbox.role, unread, hidden_unread, selected)).on_hover_text(tip);
                                        if reveal && here {
                                            row.scroll_to_me(None);
                                            revealed = true;
                                        }
                                        // The arrow sits in the margin left of the row, drawn as the accounts' own.
                                        if let Some(folded) = folding {
                                            let side = ui.spacing().icon_width;
                                            let spot = egui::Rect::from_center_size(egui::pos2(row.rect.left() - 9.0, row.rect.center().y), vec2(side, side));
                                            let arrow = ui.interact(spot, ui.id().with(("fold", &mailbox.name)), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
                                            views::fold_arrow(ui, if folded { 0.0 } else { 1.0 }, &arrow);
                                            if arrow.on_hover_text(if folded { "Show the folders inside" } else { "Hide the folders inside" }).clicked() {
                                                fold = Some(open_key(&mailbox.name));
                                            }
                                        }
                                        if row.clicked() {
                                            chosen = Some((view.serial, i));
                                        }
                                        // Messages are dropped on any folder but their own: of their account, another or this computer.
                                        let takes = |d: &Dragged| d.0.iter().all(|id| self.archive.locate(*id).ok().flatten().is_none_or(|at| at.folder != mailbox.name || at.account != view.account.key()));
                                        if row.dnd_hover_payload::<Dragged>().is_some_and(|d| takes(&d)) {
                                            ui.painter().rect_stroke(row.rect, egui::CornerRadius::same(theme::CONTROL_RADIUS), egui::Stroke::new(2.0, t.accent), egui::StrokeKind::Inside);
                                        }
                                        if let Some(d) = row.dnd_release_payload::<Dragged>().filter(|d| takes(d)) {
                                            dropped = Some((d.0.clone(), view.serial, i));
                                        }
                                        // What emptying would erase: the messages listed here (worked out only when the menu is open).
                                        let listed = || self.archive.messages(&view.account.key(), &mailbox.name).map_or(0, |m| m.len());
                                        views::context_menu(&row, |ui| {
                                            // Only what can be done here is listed: no new folders in Trash or Spam, and the
                                            // Inbox and the other folders with a role keep their names (the app finds some by name).
                                            let can_add = !view.in_trash_or_spam(&mailbox.name);
                                            let own = mailbox.role == Role::Other;
                                            if can_add && ui.button("New folder…").clicked() {
                                                new_inside = Some((view.serial, Some(i)));
                                                ui.close();
                                            }
                                            if own && ui.button("Rename…").clicked() {
                                                rename = Some((view.serial, i));
                                                ui.close();
                                            }
                                            // In the trash there is nowhere left to put it: it goes for good, and says so.
                                            let in_trash = view.mailboxes.iter().any(|m| m.role == Role::Trash && views::is_inside(&mailbox.name, &m.name, mailbox.delimiter));
                                            let label = if in_trash { "Delete for good…" } else { "Delete folder…" };
                                            if own && ui.button(RichText::new(label).color(t.danger)).clicked() {
                                                delete = Some((view.serial, i));
                                                ui.close();
                                            }
                                            if (can_add || own) && matches!(mailbox.role, Role::Inbox | Role::Trash | Role::Junk) {
                                                ui.separator();
                                            }
                                            let inside = if mailbox.role == Role::Trash { view.mailboxes.iter().filter(|m| views::is_inside(&m.name, &mailbox.name, mailbox.delimiter)).count() } else { 0 };
                                            folder_menu(ui, mailbox.role, (listed(), mailbox.total, inside), self.settings.hold_suspicious && !on_computer, &mut recheck, &mut empty, (view.serial, i));
                                        });
                                    }
                            };
                            // The folders on this computer sit right under its heading, with Drafts and the Outbox after them.
                            if on_computer {
                                body(ui);
                                show_places(ui, &mut local);
                                continue;
                            }
                            let header = egui::CollapsingHeader::new(title)
                                .icon(views::fold_arrow)
                                .id_salt(view.serial)
                                .default_open(!self.settings.folded.contains(&view.account.key()))
                                .open((reveal && self.selected.is_some_and(|(s, _)| s == view.serial)).then_some(true))
                                .show(ui, body);
                            // Offline is a state, not news: a badge on the account, and why on a click.
                            if let Some(why) = view.offline.as_ref().filter(|_| view.error.is_none() && !self.work_offline) {
                                let galley = ui.painter().layout_no_wrap("offline".into(), egui::FontId::proportional(12.0), t.text_dim);
                                let row = header.header_response.rect;
                                let size = galley.size() + egui::vec2(16.0, 6.0);
                                let pill = egui::Rect::from_center_size(egui::pos2(row.right() - 8.0 - size.x / 2.0, row.center().y), size);
                                let badge = ui.interact(pill, ui.id().with(("offline", view.serial)), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
                                ui.painter().rect_filled(pill, egui::CornerRadius::same(11), if badge.hovered() { t.border } else { t.hover });
                                ui.painter().galley(pill.center() - galley.size() / 2.0, galley, t.text_dim);
                                egui::Popup::from_toggle_button_response(&badge).show(|ui| {
                                    ui.set_max_width(280.0);
                                    ui.label(RichText::new(format!("{} cannot be reached", view.account.imap.host)).size(14.0).strong().color(t.text));
                                    ui.add(egui::Label::new(RichText::new(why).size(13.0).color(t.text_dim)).wrap());
                                    ui.add_space(4.0);
                                    ui.add(egui::Label::new(RichText::new("The mail stored on this computer is shown meanwhile, and the server is asked again on its own.").size(13.0).color(t.text_dim)).wrap());
                                });
                            } else if let Some(quota) = view.quota_warning() {
                                // Nearly full: a mark on the account, how full on hover, its settings on a click.
                                let row = header.header_response.rect;
                                let spot = egui::Rect::from_center_size(egui::pos2(row.right() - 8.0 - icons::SIZE / 2.0, row.center().y), egui::Vec2::splat(icons::SIZE + 6.0));
                                let mark = ui.interact(spot, ui.id().with(("quota", view.serial)), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
                                if mark.hovered() {
                                    ui.painter().rect_filled(spot, egui::CornerRadius::same(6), t.hover);
                                }
                                Icon::CircleAlert.image(icons::SIZE, t.danger).paint_at(ui, spot.shrink(3.0));
                                let used = quota.storage.map_or_else(String::new, |(used, limit)| format!(" ({} of {})", attachments::human_size(used * 1024), attachments::human_size(limit * 1024)));
                                let mark = mark.on_hover_text(format!("The mailbox on the server is {}% full{used}. Click for the account's settings.", quota.percent()));
                                mark.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Mailbox nearly full"));
                                if mark.clicked() {
                                    edit = Some(view.serial);
                                }
                            }
                            if header.header_response.clicked() {
                                fold = Some(view.account.key());
                            }
                            views::context_menu(&header.header_response, |ui| {
                                if ui.button("Account settings…").clicked() {
                                    edit = Some(view.serial);
                                    ui.close();
                                }
                                if ui.button("Folders…").clicked() {
                                    folders = Some(view.serial);
                                    ui.close();
                                }
                                if ui.button("Remove account…").clicked() {
                                    removed = Some(view.serial);
                                    ui.close();
                                }
                            });
                        }
                        if self.accounts.is_empty() {
                            ui.label(RichText::new("No accounts yet").color(t.text_dim));
                        }
                    });
                });
            });
        });
        if revealed {
            self.reveal_folder = false;
        }
        // Remembered for the next start; within a session egui keeps the state itself.
        if let Some(key) = fold {
            if !self.settings.folded.remove(&key) {
                self.settings.folded.insert(key);
            }
            self.save_settings();
        }
        SidebarOutcome { chosen, suspicious, recheck, empty, recheck_all, empty_all, removed, edit, folders, add, all, local, all_suspicious, all_role, dropped, new_inside, rename, delete, label, saved }
    }

    /// Search, refresh and the message list. Returns the message the user clicked and whether to add an account.
    fn message_list(&mut self, ui: &mut egui::Ui, t: &theme::Tokens) -> (Option<MessageId>, bool) {
        let (mut opened, mut add, mut refresh) = (None, false, false);
        let mut kept_choice: Option<(u64, drafts::DraftData, views::DraftAction)> = None;
        let mut ask_spam = false;
        let (mut pinned, mut toggled, mut ranged): (Option<MessageId>, Option<MessageId>, Option<MessageId>) = (None, None, None);
        let mut clicked_hit: Option<(u64, Hit, bool)> = None;
        let mut sorted: Option<Sort> = None;
        // A command chosen from a row's right-click menu, with the messages it acts on.
        let mut from_menu: Option<(Vec<MessageId>, Command)> = None;
        // A right-click acts on the picked messages when it is on one of them, else on its own row.
        let menu_ids = |picked: &[MessageId], id: MessageId| if picked.len() >= 2 && picked.contains(&id) { picked.to_vec() } else { vec![id] };
        let mut header = views::HeaderAction::default();
        let (reveal, view, row_h) = (self.list_reveal.take(), self.list_view, self.list_row_h());
        let (table, columns) = (self.settings.list_layout == ListLayout::Table, self.settings.columns);
        // Taken by the first frame with rows: mail still loading keeps the request until it is there.
        let (to_end, mut ended) = (self.list_to_end, false);
        let frame = egui::Frame::new().fill(t.surface);
        let list = egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            if self.accounts.is_empty() {
                add = views::empty_state(ui, t, "Welcome to BeaverMail", "Add an account to start reading your mail.", Some("Add account"));
                return;
            }
            if !self.searching() {
                self.search_opened = None;
            }
            ui.add_space(12.0);
            // The folders `in:` may mean, under the box while one is typed: Up and Down choose, Enter or a
            // click takes one, Esc hides them. The keys are taken before the box sees them, when they were shown.
            let hints_id = egui::Id::new("search folders");
            let (was_shown, last_pick, hidden_for) = ui.data(|d| d.get_temp::<(bool, usize, String)>(hints_id)).unwrap_or_default();
            let (step, take, esc) = if was_shown {
                ui.input_mut(|i| (isize::from(i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)) - isize::from(i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)), i.consume_key(egui::Modifiers::NONE, egui::Key::Enter), i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)))
            } else {
                (0, false, false)
            };
            let mut field = None;
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                let width = ui.available_width() - 2.0 * theme::CONTROL_H - 24.0;
                let focus = std::mem::take(&mut self.focus_search);
                field = Some(views::search_box(ui, t, &mut self.query, "Search mail  ( / )", width, focus)
                    .on_hover_text(format!("Search the folder shown, as stored on this computer; the labels under the box look further.\nWords, \"a phrase\", from:ada, to:bob, subject:invoice, in:inbox (in: lists the folders), is:unread, has:attachment, label:work, after:2026-09-01, before:2026-10\n\nAll commands and their keys: {}", Command::Palette.keys(ui.ctx()))));
                // The same search from fields, read from the box and written back to it.
                let options = icons::button(ui, t, Icon::Sliders, "Search options: from, to, subject, dates…", true, self.search_options);
                // Not a popup: egui keeps one open at a time, so the label list inside would close it.
                if options.clicked() {
                    self.search_options = !self.search_options;
                    if self.search_options {
                        self.search_fields = search_form::Fields::parse(&self.query);
                    }
                }
                if self.search_options {
                    let frame = egui::Frame::popup(ui.style()).inner_margin(egui::Margin::same(20));
                    let width = 400.0 + 40.0;
                    let form = egui::Area::new(egui::Id::new("search_options")).order(egui::Order::Foreground).fixed_pos(pos2(options.rect.right() - width, options.rect.bottom() + 6.0)).show(ui.ctx(), |ui| {
                        frame.show(ui, |ui| {
                            ui.set_width(400.0);
                            match search_form::panel(ui, t, &mut self.search_fields) {
                                Some(search_form::Done::Search) => {
                                    self.query = self.search_fields.query();
                                    self.search_options = false;
                                }
                                Some(search_form::Done::Clear) => {
                                    self.query.clear();
                                    self.search_options = false;
                                }
                                None => {}
                            }
                        });
                    });
                    // Closed by a click outside it, as a menu, but not by one in a list it opened (the
                    // labels), which lies over the window as it does; and by Esc.
                    let (clicked, at, esc) = ui.input(|i| (i.pointer.primary_clicked(), i.pointer.interact_pos(), i.key_pressed(egui::Key::Escape)));
                    let outside = clicked
                        && at.is_some_and(|at| !form.response.rect.contains(at) && !options.rect.contains(at) && ui.ctx().layer_id_at(at).is_none_or(|layer| layer.order < egui::Order::Foreground));
                    if outside || (esc && !egui::Popup::is_any_open(ui.ctx())) {
                        self.search_options = false;
                    }
                }
                if self.syncing > 0 {
                    ui.allocate_ui(vec2(theme::CONTROL_H - 4.0, theme::CONTROL_H - 4.0), |ui| ui.centered_and_justified(|ui| views::slow_spinner(ui, 16.0))).response.on_hover_text("Syncing…");
                } else {
                    refresh = icons::button(ui, t, Icon::Refresh, "Refresh", true, false).clicked();
                }
            });
            if let Some(field) = field.filter(|f| f.has_focus() || f.lost_focus()) {
                let typed = typing_folder(&self.query).map(|(at, typed)| (at, typed.to_lowercase()));
                let hidden = esc || hidden_for == self.query;
                let found: Vec<_> = match &typed {
                    Some((_, typed)) if !hidden => self.search_folders().into_iter().filter(|(name, path, _)| path.to_lowercase().contains(typed.as_str()) || name.to_lowercase().contains(typed.as_str())).take(8).collect(),
                    _ => Vec::new(),
                };
                let pick = if was_shown { last_pick.saturating_add_signed(step).min(found.len().saturating_sub(1)) } else { 0 };
                let mut picked = take.then_some(pick).filter(|_| !found.is_empty());
                if !found.is_empty() {
                    egui::Popup::from_response(&field).open(true).width(field.rect.width().min(360.0)).style(views::menu_look).show(|ui| {
                        ui.spacing_mut().interact_size.y = 28.0; // a list, not a row of 40-point controls
                        for (i, (_, path, account)) in found.iter().enumerate() {
                            let mut job = egui::text::LayoutJob::default();
                            job.append(path, 0.0, egui::TextFormat::simple(egui::FontId::proportional(14.0), t.text));
                            if let Some(account) = account {
                                job.append(account, 8.0, egui::TextFormat::simple(egui::FontId::proportional(13.0), t.text_dim));
                            }
                            // Taken on the press, before the box lets go of the keys.
                            let row = ui.add(egui::Button::selectable(i == pick, job).truncate().min_size(vec2(ui.available_width(), 0.0)).sense(egui::Sense::CLICK));
                            if row.clicked() || row.is_pointer_button_down_on() {
                                picked = Some(i);
                            }
                        }
                    });
                }
                if let (Some(i), Some((at, _))) = (picked, typing_folder(&self.query)) {
                    self.query = format!("{}{}", &self.query[..at], in_folder("", &found[i].0));
                    field.request_focus();
                    // The cursor after the folder, ready for the next word.
                    if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), field.id) {
                        state.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(self.query.chars().count()))));
                        state.store(ui.ctx(), field.id);
                    }
                }
                let shown = !found.is_empty() && picked.is_none();
                ui.data_mut(|d| d.insert_temp(hints_id, (shown, pick, if esc { self.query.clone() } else if hidden_for == self.query { hidden_for } else { String::new() })));
                // The box keeps Esc for the list while they are shown, and arrows move through them.
                ui.memory_mut(|m| m.set_focus_lock_filter(field.id, egui::EventFilter { vertical_arrows: shown, escape: shown, ..Default::default() }));
            } else if was_shown {
                ui.data_mut(|d| d.insert_temp(hints_id, (false, 0, hidden_for)));
            }
            if self.searching() && self.local.is_none() {
                ui.add_space(8.0);
                let mut scope = self.search_scope;
                let mut other = None;
                ui.horizontal(|ui| {
                    ui.add_space(16.0);
                    ui.label(RichText::new("Search in").size(13.0).color(t.text_dim));
                    let named = names_folder(&self.query);
                    let shown_role = if self.unified { Some(self.unified_role) } else { self.selected.and_then(|(s, i)| Some(self.view(s)?.mailboxes.get(i)?.role)) };
                    for (choice, label, tip) in self.scopes() {
                        let icon = match choice {
                            Scope::Folder => shown_role.map_or(Icon::Folder, views::role_icon),
                            Scope::Account => Icon::Mail,
                            Scope::Everywhere => Icon::Globe,
                        };
                        let on = scope == choice && !named;
                        let button = ui.add_enabled(!named, egui::Button::selectable(on, (icon.image(icons::SIZE, if on { t.accent } else { t.text_dim }), label)));
                        if button.on_hover_text(tip).on_disabled_hover_text("The search names its folder itself (in:…)").clicked() {
                            scope = choice;
                        }
                    }
                    let look = egui::containers::menu::MenuConfig::new().style(views::menu_look);
                    egui::containers::menu::MenuButton::new((Icon::Folder.image(icons::SIZE, t.text_dim), "Other folder…")).config(look.clone()).ui(ui, |ui| {
                        // What is typed stays while the menu is reopened, until a folder is picked.
                        let id = ui.id().with("search");
                        let mut filter: String = ui.data_mut(|d| d.get_temp(id)).unwrap_or_default();
                        // The box centres itself in all the height it is given: a menu would give it the screen's.
                        let search = ui.allocate_ui_with_layout(vec2(240.0, theme::CONTROL_H), Layout::left_to_right(Align::Center), |ui| views::search_box(ui, t, &mut filter, "Search folders", 240.0, true)).inner;
                        let needle = filter.trim().to_lowercase();
                        let found: Vec<_> = self.search_folders().into_iter().filter(|(name, path, _)| path.to_lowercase().contains(&needle) || name.to_lowercase().contains(&needle)).collect();
                        let enter = search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                            for (i, (name, path, account)) in found.iter().enumerate() {
                                let label = account.as_ref().map_or_else(|| path.clone(), |a| format!("{path}  ·  {a}"));
                                if ui.button(label).clicked() || (enter && i == 0) {
                                    other = Some(name.clone());
                                    ui.close();
                                }
                            }
                            if found.is_empty() {
                                ui.label(RichText::new("No folder matches").color(t.text_dim));
                            }
                        });
                        if other.is_some() {
                            filter.clear();
                        }
                        ui.data_mut(|d| d.insert_temp(id, filter));
                    }).0.on_hover_text("Search one folder of your choice; writes in:… in the box");
                    ui.add_space(12.0);
                    {
                        let query = self.query_to_save();
                        let searches = &self.settings.saved_searches;
                        // The one opened from the sidebar, now changed: kept as it was, updated, or saved apart.
                        let opened = searches.iter().position(|s| s.query == query).map(|_| None).unwrap_or_else(|| searches.iter().position(|s| Some(s.name.as_str()) == self.search_opened.as_deref()));
                        let saved = searches.iter().any(|s| s.query == query);
                        match opened.filter(|_| !saved) {
                            Some(i) => {
                                let name = searches[i].name.clone();
                                egui::containers::menu::MenuButton::new((Icon::BookmarkPlus.image(icons::SIZE, t.text_dim), "Save…")).config(look).ui(ui, |ui| {
                                    if ui.button(format!("Update \"{name}\"")).clicked() {
                                        self.settings.saved_searches[i].query = query.clone();
                                        self.save_settings();
                                        ui.close();
                                    }
                                    if ui.button("Save as new…").clicked() {
                                        self.naming_search = Some(NamingSearch { index: None, name: String::new(), query: query.clone() });
                                        ui.close();
                                    }
                                });
                            }
                            None if saved => {}
                            None => {
                                if ui.add(egui::Button::image_and_text(Icon::BookmarkPlus.image(icons::SIZE, t.text_dim), "Save search…")).on_hover_text("Keep this search in the sidebar, under Saved searches").clicked() {
                                    self.naming_search = Some(NamingSearch { index: None, name: String::new(), query });
                                }
                            }
                        }
                    }
                });
                if let Some(folder) = other {
                    self.query = in_folder(&self.query, &folder);
                }
                if scope != self.search_scope {
                    self.search_scope = scope;
                    self.searched.clear(); // asked again, there
                }
            }
            let with_task = self.task_messages();
            let shown = self.visible();
            let can_move = self.show_suspicious && self.holding() && !shown.is_empty();
            // The table orders by its column titles; the cards by a menu at the end of this line.
            let sort = self.sort();
            let sortable = self.local.is_none() && self.sort_key().is_some() && self.settings.list_layout == ListLayout::Cards;
            let summary = self.folder_summary();
            if summary.is_some() || sortable {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add_space(16.0);
                    if let Some(summary) = summary {
                        ui.label(RichText::new(summary).size(13.0).color(t.text_dim));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(12.0);
                        if can_move {
                            ask_spam = ui.button("Move all to Spam…").on_hover_text("Move every message held here to the server's Spam folder and mark their senders as spam").clicked();
                        }
                        if sortable {
                            sorted = views::sort_menu(ui, t, sort);
                        }
                    });
                });
            }
            ui.add_space(6.0);
            if let Some(local) = self.local {
                let about = match local {
                    Local::Drafts => "Drafts not on the server yet  ·  they go to the account's Drafts folder when it can be reached",
                    Local::Outbox => "Outbox  ·  sent as soon as the server can be reached",
                    Local::Scheduled => "Scheduled  ·  sent at their time while BeaverMail is open",
                };
                ui.horizontal(|ui| {
                    ui.add_space(16.0);
                    ui.label(RichText::new(about).size(13.0).color(t.text_dim));
                });
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for (serial, draft) in self.kept(local) {
                        let action = views::draft_row(ui, t, draft);
                        if !matches!(action, views::DraftAction::None) {
                            kept_choice = Some((*serial, draft.clone(), action));
                        }
                    }
                });
                return;
            }
            if self.searching() {
                if self.hits.is_empty() {
                    // Not found where it looked: offer the widest place before the user thinks it is gone.
                    let scopes = self.scopes();
                    let here = scopes.iter().find(|(s, ..)| *s == self.search_scope).filter(|_| self.search_scope != Scope::Everywhere && !names_folder(&self.query));
                    let wider = here.map(|_| if self.accounts.len() > 1 { "Search everywhere" } else { "Search all folders" });
                    let title = here.map_or("No results".to_owned(), |(_, l, _)| format!("Not in {l}"));
                    // Then the servers, for what is not on this computer.
                    let asked = self.server_seq == self.search_seq;
                    if asked && !self.server_progress.is_empty() {
                        let (folder, done, total) = self.server_searching();
                        if views::server_searching(ui, t, &folder, done, total) {
                            self.stop_server_search();
                        }
                        return;
                    }
                    let (hint, action) = match (wider, asked) {
                        (Some(_), _) => ("Nothing stored on this computer matches. Try fewer words.".to_owned(), wider),
                        (None, false) => (format!("{}. Older mail, or mail never downloaded, may be on the server.", self.kept_here()), Some("Search on the server")),
                        (None, true) => ("Nothing matches, here or on the server. Try fewer words.".to_owned(), None),
                    };
                    if views::empty_state(ui, t, &title, &hint, action) {
                        if wider.is_some() {
                            self.search_scope = Scope::Everywhere;
                            self.searched.clear();
                        } else {
                            self.search_server();
                        }
                    }
                    return;
                }
                // Asked of the server, or being asked; once it has answered the count above says so.
                let state = if self.server_seq != self.search_seq {
                    Some(views::ServerSearch::Offer(self.kept_here()))
                } else if !self.server_progress.is_empty() {
                    let (folder, done, total) = self.server_searching();
                    Some(views::ServerSearch::Running(folder, done, total))
                } else {
                    None
                };
                if let Some(state) = state
                    && views::server_bar(ui, t, &state)
                {
                    match state {
                        views::ServerSearch::Offer(_) => self.search_server(),
                        views::ServerSearch::Running(..) => self.stop_server_search(),
                    }
                }
                ui.spacing_mut().item_spacing.y = 0.0; // rows touch, so row `i` starts at `i` times the row height
                if table {
                    header = views::table_header(ui, t, self.sort(), columns);
                }
                let with_task = self.task_messages();
                let area = list_area(reveal, view, row_h, None);
                let shown_rows = area.show_rows(ui, row_h, self.hits.len(), |ui, range| {
                    for (serial, hit) in &self.hits[range] {
                        let id = hit.message.id;
                        let selected = if self.picked.len() >= 2 { self.picked.contains(&id) } else { self.message == Some(id) };
                        let row = if table {
                            views::table_row(ui, t, &hit.message, selected, Some(&hit.folder), None, 1, None, columns, row_h, with_task.contains(&hit.message.message_id))
                        } else {
                            views::message_row(ui, t, &hit.message, selected, Some(&hit.folder), None, 1, None, with_task.contains(&hit.message.message_id))
                        };
                        let ids = menu_ids(&self.picked, id);
                        views::context_menu(&row, |ui| from_menu = self.message_menu(ui, &ids).map(|c| (ids.clone(), c)).or(from_menu.take()));
                        row.dnd_set_drag_payload(Dragged(if self.picked.contains(&id) { self.picked.clone() } else { vec![id] }));
                        let (ctrl, shift) = ui.input(|i| (i.modifiers.command, i.modifiers.shift));
                        let keep = row.double_clicked() || row.triple_clicked() || row.middle_clicked();
                        if row.clicked() && !keep && ctrl {
                            toggled = Some(id);
                        } else if row.clicked() && !keep && shift {
                            ranged = Some(id);
                        } else if keep || row.clicked() {
                            clicked_hit = Some((*serial, hit.clone(), keep));
                        }
                    }
                });
                self.list_view = (shown_rows.state.offset.y, shown_rows.inner_rect.height());
                return;
            }
            if shown.is_empty() {
                let (title, hint) = if self.show_suspicious && self.holding() {
                    ("Nothing suspicious", "Mail from new senders that fails a check is held here, apart from the Inbox.")
                } else if self.query.trim().is_empty() {
                    ("Nothing here", "This folder has no messages.")
                } else {
                    ("No results", "No loaded message matches your search.")
                };
                views::empty_state(ui, t, title, hint, None);
                return;
            }
            ui.spacing_mut().item_spacing.y = 0.0; // rows touch, so row `i` starts at `i` times the row height
            if table {
                header = views::table_header(ui, t, sort, columns);
            }
            let area = list_area(reveal, view, row_h, to_end.then_some(shown.len()));
            ended = to_end;
            let threaded = self.threaded();
            let latest = self.conversation_dates();
            let shown_rows = area.show_rows(ui, row_h, shown.len(), |ui, range| {
                for message in &shown[range] {
                    let warning = self.correction(message.id).and_then(|(_, warning)| warning);
                    // A conversation's row: its latest message here, bold while any of it is unread.
                    let (count, unread) = if threaded { (self.conversations.members(message.id).len(), self.conversations.unread(message.id)) } else { (1, message.unread) };
                    let open = self.message.is_some_and(|id| if threaded { self.conversations.same(id, message.id) } else { id == message.id });
                    let selected = if self.picked.len() >= 2 { self.picked.contains(&message.id) } else { open };
                    // The date of the conversation's latest message, the one it is ordered by.
                    let received = latest.get(&message.id).map_or_else(|| message.received.clone(), |l| l.1.clone());
                    let summary = MessageSummary { unread, received, ..(*message).clone() };
                    let mark = self.origin.get(&message.id).and_then(|s| self.accounts.iter().position(|v| v.serial == *s)).filter(|_| self.unified).map(theme::account_color);
                    let row = if table {
                        views::table_row(ui, t, &summary, selected, None, warning, count, mark, columns, row_h, with_task.contains(&message.message_id))
                    } else {
                        views::message_row(ui, t, &summary, selected, None, warning, count, mark, with_task.contains(&message.message_id))
                    };
                    let ids = menu_ids(&self.picked, message.id);
                    views::context_menu(&row, |ui| from_menu = self.message_menu(ui, &ids).map(|c| (ids.clone(), c)).or(from_menu.take()));
                    // The picked messages go together when one of them is dragged.
                    row.dnd_set_drag_payload(Dragged(if self.picked.contains(&message.id) { self.picked.clone() } else { vec![message.id] }));
                    let (ctrl, shift) = ui.input(|i| (i.modifiers.command, i.modifiers.shift));
                    // A click just before the double click makes egui count three: that opens the tab too.
                    if row.double_clicked() || row.triple_clicked() || row.middle_clicked() {
                        pinned = Some(message.id);
                    } else if row.clicked() && ctrl {
                        toggled = Some(message.id);
                    } else if row.clicked() && shift {
                        ranged = Some(message.id);
                    } else if row.clicked() {
                        opened = Some(message.id);
                    }
                }
            });
            self.list_view = (shown_rows.state.offset.y, shown_rows.inner_rect.height());
        });
        let list = list.response.rect;
        if self.pane == Some(Pane::List) {
            pane_ring(ui, t, list);
        }
        if opened.is_some() || pinned.is_some() || toggled.is_some() || ranged.is_some() || clicked_hit.is_some() {
            self.pane = None; // a click in the list puts the keys back on it
        }
        if refresh {
            self.refresh();
        }
        if ended {
            self.list_to_end = false;
        }
        if let Some((ids, command)) = from_menu {
            self.run_on(ids, command);
        }
        if let Some(sort) = sorted.or(header.sort) {
            self.set_sort(sort);
        }
        if let Some((columns, done)) = header.resized {
            self.settings.columns = columns;
            if done {
                self.save_settings();
            }
        }
        self.confirm_spam |= ask_spam;
        // The copy of a draft kept on this computer opens the draft, to go on writing it.
        if self.role() == Role::Drafts
            && self.compose.is_none()
            && let Some((serial, draft)) = opened.or(pinned).and_then(|id| self.draft_of(id))
        {
            (opened, pinned) = (None, None);
            self.kept_action(serial, draft, views::DraftAction::Open);
        }
        if let Some(id) = pinned {
            self.open_message(id, true);
        }
        if let Some(id) = toggled {
            self.toggle_pick(id);
        }
        if let Some(id) = ranged {
            self.pick_range(id);
        }
        if let Some((serial, hit, pin)) = clicked_hit {
            if pin || self.settings.reading_pane {
                self.open_hit(serial, &hit, pin);
            } else {
                self.message = Some(hit.message.id); // selected, as in the folder's list
            }
        }
        if let Some((serial, draft, action)) = kept_choice {
            self.kept_action(serial, draft, action);
        }
        (opened, add)
    }

    /// The open message with its action bar. Returns the action the user chose.
    fn reader(&mut self, ui: &mut egui::Ui, t: &theme::Tokens) -> ReaderOutcome {
        if self.showing_source() {
            self.source_page(ui, t);
            return ReaderOutcome::default();
        }
        let mut out = ReaderOutcome::default();
        let with_task = self.task_messages();
        let can_make_task = self.default_task_list().is_ok();
        let scroll = self.reader_scroll.take();
        // The open message's conversation, oldest first, when the list shows conversations.
        let conversation: Vec<MessageSummary> = match self.message.filter(|_| self.threaded()) {
            Some(id) => self.conversations.members(id).iter().filter_map(|m| self.summary_of(*m).cloned()).collect(),
            None => Vec::new(),
        };
        let whole = self.whole_conversation;
        // A long conversation, or a long message on its own or in a short one.
        let long = self.body.as_ref().is_some_and(|b| b.data.text.chars().count() >= SUMMARY_CHARS);
        let offer_summary = assistant::ready(&self.settings.assistant) && (conversation.len() >= SUMMARY_FROM || long);
        // The summary of this conversation, not of one opened before.
        let summary = self.summary.as_ref().filter(|(of, _)| self.message.is_some_and(|m| self.conversations.same(*of, m))).map(|(_, s)| s.clone());
        let work_offline = self.work_offline;
        // The correction that makes sense for the tab's message; the reasons are the warnings shown above it.
        let correction = self.message.and_then(|id| self.correction(id)).map(|(choice, _)| choice);
        let (settings, view_modes, selected_files) = (self.settings.clone(), self.view_modes.clone(), self.attach_selected.clone());
        // What the calendars say about the invitations of the open messages, worked out before drawing.
        let carried: Vec<(MessageId, String)> = self
            .message
            .zip(self.body.as_ref())
            .into_iter()
            .map(|(id, b)| (id, &b.data))
            .chain(self.unfolded.iter().filter_map(|u| Some((u.id, &u.body.as_ref()?.as_ref().ok()?.data))))
            .filter_map(|(id, data)| Some((id, data.calendar.clone()?)))
            .collect();
        let invites: std::collections::HashMap<MessageId, (beavermail_carddav::ical::Calendar, calview::InviteInfo)> =
            carried.into_iter().map(|(id, ics)| (id, self.invite_info(&ics))).collect();
        // The message in the reader is its tab's: it may come from another folder than the one shown.
        let open = self.open_tab().map(|t| (t.message.clone(), t.role, t.serial));
        let server_host = open.as_ref().and_then(|(_, _, serial)| self.view(*serial)?.source.as_ref()).map(|s| s.auth_server()).unwrap_or_default();
        let role = open.as_ref().map_or(Role::Other, |(_, role, _)| *role);
        let current = open.map(|(message, ..)| message);
        let folded_anchor = self.folded_anchor;
        let frame = egui::Frame::new().fill(t.surface);
        let in_tab = self.in_tab;
        let picked = if in_tab { 0 } else { self.picked.len() };
        let picked_unread = self.picked.iter().any(|id| self.summary_of(*id).is_some_and(|m| m.unread));
        let folder_role = self.picked_role();
        let draw = |ui: &mut egui::Ui| {
            if picked >= 2 {
                out.bulk = views::picked_panel(ui, t, picked, picked_unread, folder_role, &mut out.move_to);
                return;
            }
            let Some(message) = current else {
                views::empty_state(ui, t, "No message selected", "Choose a message from the list to read it. Double-click to open it in a tab.", None);
                return;
            };
            // Answers go to the latest message of the conversation, as in every threaded client.
            let latest = conversation.last().map_or(message.id, |m| m.id);
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                let archived = role == Role::Archive;
                let ctx = ui.ctx().clone();
                let answers = [
                    (Icon::Reply, Command::Reply, Action::Reply),
                    (Icon::ReplyAll, Command::ReplyAll, Action::ReplyAll),
                    (Icon::Forward, Command::Forward, Action::Forward),
                ];
                for (icon, command, what) in answers {
                    if icons::button(ui, t, icon, &command.tip(&ctx), true, false).clicked() {
                        out.action = Some((latest, what));
                    }
                }
                ui.add_space(8.0);
                let key = |c: Command| c.keys(&ctx);
                let tools = [
                    (Icon::Archive, Command::Archive.tip(&ctx), Action::Archive, !archived),
                    (
                        if message.unread { Icon::MailOpen } else { Icon::Mail },
                        format!("{} ({})", if message.unread { "Mark as read" } else { "Mark as unread" }, key(Command::ToggleRead)),
                        Action::Unread(!message.unread),
                        true,
                    ),
                    (Icon::Trash, if role == Role::Trash { format!("Delete permanently ({})", key(Command::Trash)) } else { Command::Trash.tip(&ctx) }, Action::Trash, true),
                ];
                for (icon, tip, what, enabled) in tools {
                    let tip = if !enabled { "Already in the archive" } else { tip.as_str() };
                    if icons::button(ui, t, icon, tip, enabled, false).clicked() {
                        out.action = Some((message.id, what));
                    }
                }
                out.move_to |= icons::button(ui, t, Icon::Folder, &Command::MoveTo.tip(&ctx), true, false).clicked();
                // Drawn pressed in while pinned.
                let tip = format!("{} ({})", if message.pinned { "Unpin" } else { "Pin to the top of the list" }, key(Command::Pin));
                if icons::button(ui, t, Icon::Pin, &tip, true, message.pinned).clicked() {
                    out.action = Some((message.id, Action::Pin(!message.pinned)));
                }
                let tip = format!("{} ({})", if message.starred { "Remove the star" } else { "Star: a flag every mail app shows" }, key(Command::Star));
                if icons::button(ui, t, Icon::Star, &tip, true, message.starred).clicked() {
                    out.action = Some((message.id, Action::Star(!message.starred)));
                }
                // Drawn pressed in once the message is a task; then it opens the task.
                let has_task = with_task.contains(&message.message_id);
                let tip = if has_task { "Open its task in Tasks".to_owned() } else if can_make_task { format!("Make a task ({})", key(Command::MakeTask)) } else { "Make a task: make a task list first, in Tasks".to_owned() };
                if icons::button(ui, t, Icon::ListChecks, &tip, has_task || can_make_task, has_task).clicked() {
                    out.task = Some(message.id);
                }
                // In Sent and Drafts the sender is the user.
                let blockable = !matches!(role, Role::Junk | Role::Sent | Role::Drafts) && !message.address.is_empty();
                let tip = match role {
                    _ if blockable => "Block sender…",
                    Role::Junk => "Already in Spam",
                    _ => "Your own mail",
                };
                if icons::button(ui, t, Icon::Ban, tip, blockable, false).clicked() {
                    out.block = Some(message.id);
                }
            });
            ui.add_space(6.0);
            ui.separator();
            let Some(body) = &mut self.body else {
                match self.body_failed.as_ref().filter(|(failed, _)| *failed == message.id) {
                    Some((_, why)) => out.retry = views::empty_state(ui, t, "This message could not be opened", why, Some("Try again")),
                    None => {
                        ui.centered_and_justified(|ui| ui.spinner());
                    }
                }
                return;
            };
            // One open message: who wrote it, what deserves a look, its attachments and its text. Every
            // open message of a conversation is drawn alike; `foldable`: its header closes it.
            let section = |ui: &mut egui::Ui, m: &MessageSummary, body: &mut OpenBody, anchor: bool, foldable: bool| -> Said {
                let mut said = Said::default();
                egui::Frame::new().stroke(egui::Stroke::new(1.0, t.border)).corner_radius(egui::CornerRadius::same(10)).inner_margin(egui::Margin::same(16)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let sense = if foldable { egui::Sense::click() } else { egui::Sense::hover() };
                    let (rect, header) = ui.allocate_exact_size(vec2(ui.available_width(), views::AVATAR), sense);
                    views::avatar(ui, t, &m.from, rect.left_center() + vec2(views::AVATAR / 2.0, 0.0), views::AVATAR);
                    let authenticity = sender::authenticity(&body.data.auth, &server_host, &m.address);
                    let suspicious = body.findings.iter().any(|f| f.level == screen::Level::Danger);
                    // Never for spam: leaving a list it sends only tells the spammer the address is read.
                    let way = unsubscribe::method(&body.data.unsubscribe, body.data.one_click, authenticity == sender::Authenticity::Verified)
                        .filter(|_| role != Role::Junk && !suspicious && !work_offline);
                    let mut text_right = rect.right();
                    ui.scope_builder(egui::UiBuilder::new().max_rect(rect).layout(Layout::right_to_left(Align::Center)), |ui| {
                        let more = icons::button(ui, t, Icon::Ellipsis, "More: Reply all, Forward, View source", true, false);
                        egui::Popup::menu(&more).style(views::menu_look).show(|ui| {
                            for (label, what) in [("Reply all", Action::ReplyAll), ("Forward", Action::Forward)] {
                                if ui.button(label).clicked() {
                                    said.answer = Some(what);
                                }
                            }
                            if ui.button("View source").clicked() {
                                said.source = true;
                            }
                        });
                        if icons::button(ui, t, Icon::Reply, "Reply to this message", true, false).clicked() {
                            said.answer = Some(Action::Reply);
                        }
                        text_right = ui.min_rect().left() - 12.0;
                        if let Some(way) = way {
                            let tip = match &way {
                                unsubscribe::Method::OneClick(_) => format!("Ask {} to stop sending this mail", way.host()),
                                unsubscribe::Method::Mail(..) => format!("Write the email {} asks for to unsubscribe", way.host()),
                                unsubscribe::Method::Page(_) => format!("Open the unsubscribe page of {}", way.host()),
                            };
                            let button = ui.button("Unsubscribe").on_hover_text(tip);
                            text_right = button.rect.left() - 12.0;
                            if button.clicked() {
                                said.unsubscribe = Some((m.from.clone(), way));
                            }
                        }
                    });
                    let left = rect.left() + views::AVATAR + 12.0;
                    let detail = if m.address.is_empty() || m.address == m.from { m.received.clone() } else { format!("{}  ·  {}", m.address, m.received) };
                    let name = views::truncated(ui, &m.from, egui::FontId::proportional(15.5), t.text, text_right - left);
                    let date = views::truncated(ui, &detail, egui::FontId::proportional(13.0), t.text_dim, text_right - left);
                    // The name and the avatar open the sender's card; the rest of the header closes the message.
                    let who = egui::Rect::from_min_size(rect.min, vec2(left - rect.left() + name.size().x, views::AVATAR));
                    let open = ui.interact(who, ui.id().with(("sender_card", m.id.0)), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Open their card: name, notes, your conversations");
                    if open.clicked() {
                        said.card = Some((m.address.clone(), m.from.clone()));
                    }
                    if foldable && header.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        said.collapse = true;
                    }
                    ui.painter().galley(pos2(left, rect.top() + 3.0), name, t.text);
                    ui.painter().galley(pos2(left, rect.top() + 23.0), date, t.text_dim);
                    ui.add_space(4.0);
                    for finding in &body.findings {
                        let color = if finding.level == screen::Level::Danger { t.danger } else { t.text_dim };
                        views::note(ui, Icon::Spam, color, &finding.text, "");
                    }
                    // One line when all is well (the details on hover); each problem on a line of its own.
                    for (text, tip, tone) in views::security_notes(body.data.encryption.as_ref(), body.data.signature.as_ref()) {
                        let (icon, color) = match tone {
                            views::Tone::Good => (Icon::Lock, t.accent),
                            views::Tone::Quiet => (Icon::Lock, t.text_dim),
                            views::Tone::Warning => (Icon::Spam, t.danger),
                        };
                        views::note(ui, icon, color, &text, &tip);
                    }
                    // In every view, though only the original could load them: the user sees who tracks.
                    if let Some(line) = views::trackers_line(&body.trackers) {
                        views::note(ui, Icon::Ban, t.text_dim, &line, "Images that only tell the sender you opened this message. They are never loaded, even when you load the others.");
                    }
                    // What the server found: a fact next to the findings, not a reassurance ("paypa1.com"
                    // verifies too), so in the quiet colour whatever it says.
                    if let Some((line, tip)) = sender::checks_line(&body.data.auth, &server_host, &m.address) {
                        let icon = if authenticity == sender::Authenticity::Verified { Icon::ShieldCheck } else { Icon::Shield };
                        views::note(ui, icon, t.text_dim, &line, &tip);
                    }
                    if let Some(choice) = correction.filter(|_| anchor) {
                        let key = screen::sender_key(&m.address);
                        let who = key.trim_start_matches('@');
                        let (text, held, button, tip) = match choice {
                            Correction::NotSpam => ("Held apart from the Inbox as suspicious.".to_owned(), true, "Not spam", format!("Show mail from {who} in the Inbox from now on")),
                            // New means never written to, not never heard from: a newsletter can stay "new" for years.
                            Correction::Spam => (format!("You have never written to {}.", if key.starts_with('@') { format!("anyone at {who}") } else { who.to_owned() }), false, "Spam", format!("Move mail from {who} to the Spam folder, now and from now on")),
                            Correction::OutOfSpam => ("In the Spam folder.".to_owned(), true, "Not spam", format!("Move it back to the Inbox, and keep mail from {who} there from now on")),
                        };
                        ui.add_space(10.0);
                        // A new sender in the Inbox can be trusted from here, before anything goes wrong.
                        let trust_tip = format!("Mail from {who} always reaches the Inbox, unless your server says it is forged");
                        let offer = (choice == Correction::Spam).then_some(trust_tip.as_str());
                        match views::mark_bar(ui, t, &text, held, button, &tip, offer) {
                            Some(views::Mark::Correct) => said.mark = Some(choice),
                            Some(views::Mark::Trust) => said.trust = true,
                            None => {}
                        }
                    }
                    if let Some((calendar, info)) = invites.get(&m.id) {
                        ui.add_space(10.0);
                        let answerable = if suspicious { Err("Answering is off: this message failed the sender checks above.") } else { Ok(()) };
                        said.invite = calview::invitation_card(ui, t, calendar, info, answerable);
                    }
                    if !body.data.to.is_empty() || !body.data.cc.is_empty() {
                        ui.add_space(6.0);
                    }
                    for (label, list) in [("To", &body.data.to), ("Cc", &body.data.cc)].into_iter().filter(|(_, l)| !l.is_empty()) {
                        // A line cut short shows every address on hover.
                        ui.add(egui::Label::new(RichText::new(format!("{label}: {}", list.join(", "))).size(13.0).color(t.text_dim)).truncate());
                    }
                    let stored = settings.mode_for(&m.address);
                    let mode = view_modes.get(&m.id).copied().unwrap_or(stored);
                    // Plain text does not show the pictures of the HTML: they are listed with the files.
                    let listed = if mode == DisplayMode::Plain { usize::MAX } else { body.data.attachments.len() };
                    // The calendar file of an invitation is its card above: not listed again.
                    let files: Vec<&beavermail_core::Attachment> = body
                        .data
                        .files()
                        .take(listed)
                        .filter(|f| body.data.calendar.is_none() || !(f.mime.eq_ignore_ascii_case("text/calendar") || f.name.to_lowercase().ends_with(".ics")))
                        .collect();
                    if !files.is_empty() {
                        ui.add_space(10.0);
                        let many = files.len() > 1;
                        let ticked: Vec<u32> = files.iter().map(|f| f.index).filter(|i| selected_files.contains(&(m.id.0, *i))).collect();
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(format!("{} attachment{}", files.len(), if many { "s" } else { "" })).size(13.0).color(t.text_dim));
                            if many {
                                let label = if ticked.is_empty() { "Save all…".to_owned() } else { format!("Save selected ({})…", ticked.len()) };
                                if ui.button(label).clicked() {
                                    said.save_many = if ticked.is_empty() { files.iter().map(|f| f.index).collect() } else { ticked };
                                }
                            }
                        });
                        ui.add_space(2.0);
                        ui.horizontal_wrapped(|ui| {
                            for file in &files {
                                if let Some(what) = views::attachment_chip(ui, t, file, many.then(|| selected_files.contains(&(m.id.0, file.index)))) {
                                    said.attachment = Some((file.index, what));
                                }
                            }
                        });
                    }
                    if body.simplified.is_some() {
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Show as").size(13.0).color(t.text_dim));
                            for (label, value) in [("Text", DisplayMode::Plain), ("Simplified", DisplayMode::Simplified), ("Original", DisplayMode::Original)] {
                                if ui.selectable_label(mode == value, label).clicked() {
                                    said.mode = Some(value);
                                }
                            }
                            if mode != stored && !m.address.is_empty() && ui.button("Always for this sender").clicked() {
                                said.remember = Some(mode);
                            }
                        });
                    }
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(12.0);
                    if let (Some(source), DisplayMode::Original) = (&body.data.html, mode) {
                        let (width, scale) = (ui.available_width(), ui.ctx().pixels_per_point());
                        // A permission given to a sender never applies to a message that fails the server's checks.
                        // Working offline nothing is fetched, whatever was allowed.
                        let remote = !work_offline && (body.remote || (settings.allows_remote(&m.address) && !suspicious));
                        if !body.original.as_ref().is_some_and(|p| p.fits(width, scale, remote)) {
                            let drawing = std::time::Instant::now();
                            body.original = original::Page::new(ui.ctx(), source, &body.data.embedded, width, scale, remote, &body.trackers);
                            log::debug!("message {}: original HTML drawn in {:.0?}", m.id.0, drawing.elapsed());
                        }
                        if body.has_remote {
                            match views::remote_bar(ui, t, remote, if suspicious { "" } else { &m.address }) {
                                Some(views::Remote::Once) => body.remote = true,
                                Some(views::Remote::Always) => said.allow_sender = Some(true),
                                Some(views::Remote::Block) => {
                                    body.remote = false;
                                    said.allow_sender = Some(false);
                                }
                                None => {}
                            }
                            ui.add_space(8.0);
                        }
                        if let Some(page) = &mut body.original {
                            said.url = page.show(ui);
                        }
                    } else {
                        let (blocks, fold) = match (&body.simplified, mode) {
                            (Some(simplified), DisplayMode::Simplified) => (simplified, body.folds.1),
                            _ => (&body.plain, body.folds.0),
                        };
                        let none = body::Pictures::new();
                        let pictures = match mode {
                            DisplayMode::Simplified => body.pictures.get_or_insert_with(|| OwnPictures::read(ui.ctx(), &body.data.embedded)).ready(ui.ctx()),
                            _ => &none,
                        };
                        said.url = body::reply_body(ui, t, blocks, pictures, fold, &mut body.quoted);
                    }
                });
                said
            };
            let mut heard: Vec<(MessageSummary, Said)> = Vec::new();
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                if let Some(scroll) = scroll {
                    let page = (ui.clip_rect().height() - 48.0).max(48.0);
                    // A positive delta moves the text down, that is, scrolls up; the area stops at its ends.
                    ui.scroll_with_delta(vec2(0.0, match scroll {
                        Scroll::Lines(n) => -48.0 * n,
                        Scroll::Pages(n) => -page * n,
                        Scroll::Edge(end) => if end { -1e7 } else { 1e7 },
                    }));
                }
                // A margin, not `ui.horizontal`: horizontal layouts do not wrap text, so a long
                // line would widen the whole panel.
                egui::Frame::new().inner_margin(egui::Margin::symmetric(28, 0)).show(ui, |ui| {
                    ui.set_max_width(ui.available_width().min(760.0));
                    ui.add_space(20.0);
                    ui.heading(&message.subject);
                    ui.add_space(12.0);
                    if conversation.len() > 1 {
                        let open: Vec<MessageId> = (!folded_anchor).then_some(message.id).into_iter().chain(self.unfolded.iter().map(|u| u.id)).collect();
                        // The latest few closed ones, so a long conversation does not push the open ones out of sight.
                        let shown_from = if whole || conversation.len() <= 6 { 0 } else { conversation.len() - 5 };
                        let hidden = conversation[..shown_from].iter().filter(|m| !open.contains(&m.id)).count();
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(format!("{} messages in this conversation", conversation.len())).size(13.0).color(t.text_dim));
                            if hidden > 0 && ui.button(format!("Show {hidden} earlier")).clicked() {
                                out.expand = true;
                            }
                            if offer_summary && summary.is_none() && assistant::summary_button(ui, t, "A few lines on the whole conversation, by the assistant") {
                                out.summarize = Some(true);
                            }
                        });
                        if let Some(state) = &summary
                            && assistant::summary_box(ui, t, state)
                        {
                            out.summarize = Some(false);
                        }
                        ui.add_space(8.0);
                        for (i, m) in conversation.iter().enumerate() {
                            if m.id == message.id && !folded_anchor {
                                heard.push((m.clone(), section(ui, m, body, true, true)));
                                ui.add_space(10.0);
                            } else if let Some(unfolded) = self.unfolded.iter_mut().find(|u| u.id == m.id) {
                                match &mut unfolded.body {
                                    Some(Ok(other)) => heard.push((m.clone(), section(ui, m, other, false, true))),
                                    // Still being read, or not readable: its row, with a word on why.
                                    state => {
                                        if views::thread_row(ui, t, m, false).on_hover_text("Close it").clicked() {
                                            heard.push((m.clone(), Said { collapse: true, ..Said::default() }));
                                        }
                                        match state {
                                            Some(Err(why)) => {
                                                ui.label(RichText::new(format!("It could not be opened: {why}")).size(13.0).color(t.danger));
                                            }
                                            _ => {
                                                ui.add(egui::Spinner::new().size(14.0));
                                            }
                                        }
                                    }
                                }
                                ui.add_space(10.0);
                            } else if i >= shown_from {
                                if views::thread_row(ui, t, m, false).on_hover_text("Open it").clicked() {
                                    out.unfold = Some(m.id);
                                }
                                ui.add_space(2.0);
                            }
                        }
                    } else {
                        if offer_summary && summary.is_none() && assistant::summary_button(ui, t, "A few lines on this message, by the assistant") {
                            out.summarize = Some(true);
                        }
                        if let Some(state) = &summary
                            && assistant::summary_box(ui, t, state)
                        {
                            out.summarize = Some(false);
                        }
                        heard.push((message.clone(), section(ui, &message, body, true, false)));
                    }
                    // As at the end of a conversation in every threaded client: answer its latest message.
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        for (icon, label, what) in [(Icon::Reply, "Reply", Action::Reply), (Icon::ReplyAll, "Reply all", Action::ReplyAll), (Icon::Forward, "Forward", Action::Forward)] {
                            if ui.add(egui::Button::image_and_text(icon.image(icons::SIZE, t.text), label)).clicked() {
                                out.action = Some((latest, what));
                            }
                        }
                    });
                    ui.add_space(28.0);
                });
            });
            for (m, said) in heard {
                out.take(&m, said);
            }
        };
        // A message tab has the window to itself; otherwise the reader is the pane on the right.
        if in_tab {
            egui::CentralPanel::default().frame(frame).show(ui, draw);
        } else {
            let reader = if self.settings.reader_below {
                let height = ui.available_height();
                egui::Panel::bottom("reader_below").frame(frame).default_size(height * 0.55).size_range(200.0..=(height - 160.0).max(200.0)).show(ui, draw)
            } else {
                egui::Panel::right("reader").frame(frame).default_size(470.0).size_range(360.0..=900.0).show(ui, draw)
            };
            if self.pane == Some(Pane::Reader) {
                pane_ring(ui, t, reader.response.rect);
            }
        }
        out
    }
}

impl eframe::App for BeaverApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        (self.settings.open_tabs, self.settings.shown_tab) = self.tabs_to_keep();
        self.save_settings();
        // Downloads and reading stop at their next message, so the window closes without waiting for them.
        for view in self.accounts.iter().chain(self.here.as_ref()) {
            view.progress.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        // What waited for Undo is done now, or the mail would come back at the next start.
        // One that cannot reach the server waits for the next run instead.
        if let Some(pending) = self.pending.take() {
            let jobs: Vec<_> = pending.items.into_iter().filter_map(|(serial, index, action, m, _)| Some((self.view(serial)?.source.clone()?, serial, index, m.id, action))).collect();
            let mut unsent: Vec<(u64, usize, MessageId, Action)> = jobs.iter().map(|(_, serial, index, id, action)| (*serial, *index, *id, action.clone())).collect();
            self.runtime.block_on(async {
                let all = async {
                    for (source, _, _, id, action) in jobs {
                        if !matches!(perform(source, id, action).await, Err(MailError::Offline(_))) {
                            unsent.retain(|c| c.2 != id);
                        }
                    }
                };
                let _ = tokio::time::timeout(std::time::Duration::from_secs(10), all).await;
            });
            if !unsent.is_empty() {
                self.offline_changes.extend(unsent);
                self.save_offline();
            }
        }
        let _ = std::fs::remove_dir_all(&self.open_dir); // the decrypted copies made to open attachments
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // A frame that keeps the window from answering goes in the diagnostic log, with where its time went.
        struct SlowFrame(std::time::Instant, Vec<(&'static str, std::time::Instant)>, String);
        impl SlowFrame {
            fn mark(&mut self, part: &'static str) {
                self.1.push((part, std::time::Instant::now()));
            }
        }
        impl Drop for SlowFrame {
            fn drop(&mut self) {
                if self.0.elapsed() > std::time::Duration::from_millis(100) {
                    let mut from = self.0;
                    let parts: Vec<String> = self.1.iter().map(|(part, at)| format!("{part} {:.0?}", at.duration_since(std::mem::replace(&mut from, *at)))).collect();
                    log::warn!("a frame took {:.0?}: {}{}", self.0.elapsed(), parts.join(", "), self.2);
                }
            }
        }
        let mut slow = SlowFrame(std::time::Instant::now(), Vec::new(), String::new());
        if !std::mem::replace(&mut self.first_frame_logged, true) {
            log::debug!("start: first frame {:.0?} after start", diag::since_start());
        }
        while let Ok(event) = self.rx.try_recv() {
            // A slow one is named in the log by its place in `Event` (Discriminant(n)).
            let (kind, started) = (std::mem::discriminant(&event), std::time::Instant::now());
            self.apply(event);
            if started.elapsed() > std::time::Duration::from_millis(30) {
                log::debug!("event {kind:?} took {:.0?}", started.elapsed());
            }
        }
        slow.mark("events");
        views::set_link_params(ui.ctx(), &self.settings.link_params);
        theme::set_labels(&self.settings.labels);
        // Address books at start, then every quarter of an hour (changes made here go at once).
        if self.contacts_synced.is_none_or(|at| at.elapsed() > std::time::Duration::from_secs(15 * 60)) {
            self.contacts_synced = Some(std::time::Instant::now());
            self.sync_contacts(None);
            self.sync_calendars(None);
        }
        // Closing the app with a message being written asks first, as Discard does. One being sent, or
        // waiting out Undo send, is kept as a draft on the way out without asking.
        if ui.ctx().input(|i| i.viewport().close_requested())
            && self.compose.as_ref().is_some_and(|c| !c.is_empty() && !c.sending)
        {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::CancelClose);
            (self.confirm_discard, self.quitting) = (true, true);
        }
        // A card edited with changes: asked first, on its own card, shown for that.
        if ui.ctx().input(|i| i.viewport().close_requested()) && !self.confirm_discard {
            let mut asked = false;
            for card in [self.card.as_mut(), self.contact_pane.as_mut()].into_iter().flatten() {
                if !asked && card.asking.is_none() && !card.leave(card::Leave::Quit) {
                    asked = true;
                }
            }
            if asked || [&self.card, &self.contact_pane].iter().any(|c| c.as_ref().is_some_and(|c| c.asking.is_some())) {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::CancelClose);
                if self.card.as_ref().is_none_or(|c| c.asking.is_none()) {
                    self.go_to(BarTab::Section(Section::Contacts));
                }
            }
        }
        // Changes still on their way to the server are waited for in a dialog, rather than in a window
        // that stops answering on the way out.
        // Tasks deleted and waiting out Undo are deleted for good: kept here, sent at the next start if not now.
        if ui.ctx().input(|i| i.viewport().close_requested()) {
            self.finish_task_delete();
        }
        let card_asking = [&self.card, &self.contact_pane].iter().any(|c| c.as_ref().is_some_and(|c| c.asking.is_some()));
        if ui.ctx().input(|i| i.viewport().close_requested()) && !self.confirm_discard && !card_asking && (self.pending.is_some() || !self.in_flight.is_empty() || self.tasks_sending() > 0) {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.send_pending();
            self.closing = true;
        }
        if self.settings.threads {
            self.conversations.update(&self.messages, &self.sent);
        }
        slow.mark("conversations");
        self.send_scheduled(ui.ctx());
        self.check_reminders(ui.ctx());
        slow.mark("scheduled");
        // The last message kept here went (or was taken back): the view goes with its row.
        if self.local.is_some_and(|l| self.kept(l).is_empty()) {
            match self.accounts.iter().find_map(|v| Some((v.serial, v.mailboxes.iter().position(|m| m.role == Role::Inbox)?))) {
                _ if self.accounts.len() >= 2 => self.show_all_inboxes(),
                Some((serial, inbox)) => self.select_mailbox(serial, inbox),
                None => self.local = None,
            }
        }
        let t = theme::Tokens::get(ui.ctx());
        self.error_banner(ui, &t);
        slow.mark("banner");
        self.status_bar(ui, &t);
        slow.mark("status bar");
        self.rail(ui, &t);
        slow.mark("rail");
        if self.in_tab && self.open_tab().is_none() {
            self.show_mail(); // its tab went with its folder or account
        }
        self.reopen_tabs();
        // A part of the app shown has its tab, however it was reached.
        if self.section != Section::Mail && !self.section_tabs.iter().any(|(s, _)| *s == self.section) {
            self.tab_seq += 1;
            self.section_tabs.push((self.section, self.tab_seq));
        }
        let bar = self.bar();
        if bar.len() > 1 {
            let entries: Vec<tabs::Entry> = bar
                .iter()
                .map(|tab| match *tab {
                    BarTab::Mail => tabs::Entry { icon: Some(Icon::Mail), title: "Mail".into(), hover: "Folders and messages (Ctrl+Tab)".into(), closable: false },
                    BarTab::Section(section) => {
                        let (icon, name, _) = section.label();
                        tabs::Entry { icon: Some(icon), title: name.into(), hover: name.into(), closable: true }
                    }
                    BarTab::Message(at) => {
                        let tab = &self.tabs[at];
                        let title = if tab.message.subject.trim().is_empty() { "(no subject)" } else { tab.message.subject.as_str() };
                        let (title, icon) = if tab.source { (format!("Source: {title}"), Some(Icon::FileCode)) } else { (title.to_owned(), None) };
                        tabs::Entry { icon, title, hover: format!("{}\n{}", tab.message.from, tab.message.subject), closable: true }
                    }
                })
                .collect();
            let current = bar.iter().position(|tab| *tab == self.current_tab()).unwrap_or(0);
            let mut event = None;
            let frame = egui::Frame::new().fill(t.bg).inner_margin(egui::Margin { left: 8, right: 8, top: 6, bottom: 0 });
            egui::Panel::top("tabs").frame(frame).show(ui, |ui| {
                event = tabs::tab_bar(ui, &t, &entries, current);
            });
            match event {
                Some(tabs::TabEvent::Activate(at)) => self.go_to(bar[at]),
                Some(tabs::TabEvent::Close(at)) => match bar[at] {
                    BarTab::Section(section) => self.close_section(section),
                    BarTab::Message(at) => self.close_tab(at),
                    BarTab::Mail => {}
                },
                Some(tabs::TabEvent::Move(from, to)) => self.move_tab(from, to),
                None => {}
            }
        }
        // Out of Mail, its folders, list and reader give the window to the section.
        let contacts = self.section != Section::Mail;
        match self.section {
            Section::Contacts => self.contacts_view(ui, &t),
            Section::Calendar => self.calendar_section(ui, &t),
            Section::Tasks => self.tasks_section(ui, &t),
            Section::Attachments => self.attachments_section(ui, &t),
            Section::Mail => {}
        }
        slow.mark("section");

        let SidebarOutcome { chosen, suspicious, recheck, empty, recheck_all, empty_all, removed, edit, folders, mut add, all, local, all_suspicious, all_role, dropped, new_inside, rename, delete, label, saved } =
            if self.in_tab || contacts { SidebarOutcome::default() } else { self.sidebar(ui, &t) };
        slow.mark("sidebar");
        // Another place picked: the search ends there, as in most mail apps.
        if all || all_suspicious || all_role.is_some() || chosen.is_some() || suspicious.is_some() || local.is_some() {
            self.close_search();
        }
        if let Some((serial, index)) = new_inside {
            let parent = index.and_then(|i| self.view(serial)?.mailboxes.get(i)).map(|m| m.name.clone());
            self.new_folder = Some(NewFolder { serial, parent, name: String::new(), busy: false, error: None, renaming: None });
        }
        if let Some((serial, index)) = rename
            && let Some(mailbox) = self.view(serial).and_then(|v| v.mailboxes.get(index))
        {
            let name = views::folder_title(&mailbox.name, mailbox.role, mailbox.delimiter);
            self.new_folder = Some(NewFolder { serial, parent: None, name, busy: false, error: None, renaming: Some(mailbox.name.clone()) });
        }
        if let Some((serial, index)) = delete {
            self.confirm_folder_delete = self.view(serial).and_then(|v| v.mailboxes.get(index)).map(|m| (serial, m.name.clone(), None));
        }
        if let Some((ids, serial, index)) = dropped {
            self.move_to_folder(ids, serial, index);
        }
        // What is being dragged follows the pointer.
        if let (Some(dragged), Some(at)) = (egui::DragAndDrop::payload::<Dragged>(ui.ctx()), ui.ctx().pointer_interact_pos()) {
            let n = dragged.0.len();
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            egui::Area::new(egui::Id::new("dragged")).order(egui::Order::Tooltip).fixed_pos(at + vec2(14.0, 10.0)).interactable(false).show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| ui.label(format!("Move {n} message{}", if n == 1 { "" } else { "s" })));
            });
        }
        if all {
            self.show_suspicious = false;
            self.show_all_inboxes();
        }
        if all_suspicious {
            if !self.unified || self.unified_role != Role::Inbox {
                self.show_all_inboxes();
            }
            self.show_suspicious = true;
            self.searched.clear(); // the same Inboxes, another side of them
        }
        if let Some(role) = all_role {
            self.show_suspicious = false;
            self.show_all(role);
        }
        if let Some(query) = label {
            self.query = query;
            self.search_scope = Scope::Everywhere;
        }
        match saved {
            Some(SavedAction::Open(i)) => self.open_saved_search(i),
            Some(SavedAction::Rename(i)) => {
                if let Some(search) = self.settings.saved_searches.get(i) {
                    self.naming_search = Some(NamingSearch { index: Some(i), name: search.name.clone(), query: search.query.clone() });
                }
            }
            Some(SavedAction::Delete(i)) if i < self.settings.saved_searches.len() => {
                let gone = self.settings.saved_searches.remove(i);
                self.save_settings();
                self.notice = Some((format!("Saved search \"{}\" deleted", gone.name), std::time::Instant::now()));
            }
            _ => {}
        }
        if let Some(local) = local {
            self.show_local(local);
        }
        if let Some(serial) = folders {
            self.choose_folders(serial);
        }
        if let Some(serial) = edit {
            self.show_settings = true;
            self.leave_settings_page(Some(SettingsPage::Account(serial)));
        }
        if let Some((serial, index)) = chosen {
            self.show_suspicious = false;
            self.select_mailbox(serial, index);
        }
        if let Some((serial, index)) = suspicious {
            if self.selected != Some((serial, index)) {
                self.select_mailbox(serial, index);
            }
            self.show_suspicious = true;
            self.searched.clear();
        }
        // A full check: every message again, with who is known worked out afresh. Opening another
        // folder checks it all anyway, since its verdicts start empty.
        if let Some((serial, index)) = recheck {
            if self.selected == Some((serial, index)) {
                self.rescreen();
            } else {
                self.show_suspicious = false;
                self.select_mailbox(serial, index);
            }
        }
        if recheck_all {
            if !self.unified || self.unified_role != Role::Inbox {
                self.show_all_inboxes();
            }
            self.rescreen();
        }
        if empty.is_some() {
            self.confirm_empty = empty.into_iter().collect();
        }
        // Only the folders with mail listed: as for one, never mail the user has not seen.
        if let Some(role) = empty_all {
            self.confirm_empty = self
                .accounts
                .iter()
                .filter_map(|v| Some((v.serial, v.mailboxes.iter().position(|m| m.role == role)?)))
                .filter(|&(serial, index)| self.view(serial).and_then(|v| self.archive.messages(&v.account.key(), &v.mailboxes[index].name).ok()).is_some_and(|l| !l.is_empty()))
                .collect();
        }
        self.confirm_remove = removed.or(self.confirm_remove);

        slow.mark("outcomes");
        self.handle_keys(ui.ctx());
        slow.mark("keys");
        // Without the reading pane only a message tab has a reader.
        let shows_reader = !contacts && (self.in_tab || self.settings.reading_pane);
        let ReaderOutcome { action, url, mode, remember, attachment, save_many, allow_sender, mark, bulk, move_to, task, unsubscribe, block, unfold, collapse, expand, summarize, trust, card, retry, source, invite } =
            if shows_reader { self.reader(ui, &t) } else { ReaderOutcome::default() };
        slow.mark("reader");
        if let Some(id) = task {
            self.make_task_of(id);
        }
        if retry && let Some(at) = self.active() {
            self.activate(at);
        }
        if let Some((address, name)) = card {
            self.open_card(&address, &name);
        }
        if let Some(id) = trust {
            self.trust(id);
        }
        self.whole_conversation |= expand;
        match (summarize, self.message) {
            (Some(true), Some(id)) => self.summarize(id),
            (Some(false), _) => self.summary = None,
            _ => {}
        }
        if let Some(id) = unfold {
            self.unfold(id);
        }
        if let Some(id) = collapse {
            if self.message == Some(id) {
                self.folded_anchor = true;
            } else {
                self.unfolded.retain(|u| u.id != id);
            }
        }
        match unsubscribe {
            // The compose window is the question: nothing goes out until Send.
            Some((_, unsubscribe::Method::Mail(to, subject, text))) => {
                let from = self.open_tab().map(|t| t.serial);
                self.start_compose(from.map(|f| compose::Compose::addressed(f, &to, &subject, &text)));
            }
            Some(asked) => self.confirm_unsubscribe = Some(asked),
            None => {}
        }
        self.confirm_block = block.or(self.confirm_block);
        if let Some(id) = source {
            self.view_source(id);
        }
        match invite {
            Some((_, calview::Invite::Open(url))) => ui.ctx().open_url(egui::OpenUrl::new_tab(url)),
            Some((id, choice)) => self.answer_invitation(id, choice),
            None => {}
        }
        if move_to && self.can(Command::MoveTo).is_ok() {
            self.run(Command::MoveTo);
        }
        if let Some(action) = bulk {
            self.request_all(self.targets(), action);
        }
        if let (Some(choice), Some(id)) = (mark, self.message) {
            self.correct(id, choice);
        }
        if let Some((id, index, what)) = attachment {
            self.use_attachment(id, index, what);
        }
        if let Some((id, indexes)) = save_many {
            self.save_attachments(id, indexes);
        }
        if let Some(url) = url {
            ui.ctx().open_url(egui::OpenUrl::new_tab(url));
        }
        if let Some((id, mode)) = mode {
            self.view_modes.insert(id, mode);
        }
        if let Some((address, allow)) = allow_sender {
            self.settings.set_remote(&address, allow);
            self.save_settings();
        }
        if let Some((address, mode)) = remember {
            self.settings.set_sender_mode(&address, mode);
            self.view_modes.clear();
            self.save_settings();
        }
        let (opened, add_from_list) = if self.in_tab || contacts { (None, false) } else { self.message_list(ui, &t) };
        slow.mark("list");
        add |= add_from_list;

        // A click shows the message beside the list; without that pane it only selects, and a double
        // click opens a tab.
        if let Some(id) = opened {
            self.move_to(id);
        }
        if let Some((id, what)) = action {
            self.request(id, what);
        }
        self.erase_dialog(ui.ctx(), &t);
        self.spam_dialog(ui.ctx(), &t);
        self.empty_dialog(ui.ctx(), &t);
        self.open_dialog(ui.ctx(), &t);
        self.settings_window(ui.ctx(), &t);
        // After Settings, so the dialogs it opens show above it.
        self.account_form(ui.ctx());
        self.remove_dialog(ui.ctx(), &t);
        self.card_dialog(ui.ctx(), &t);
        self.card_delete_dialog(ui.ctx(), &t);
        self.new_contact_dialog(ui.ctx(), &t);
        self.import_dialog(ui.ctx(), &t);
        self.new_folder_dialog(ui.ctx(), &t);
        self.saved_search_dialog(ui.ctx(), &t);
        self.folders_dialog(ui.ctx(), &t);
        self.folder_delete_dialog(ui.ctx(), &t);
        self.book_remove_dialog(ui.ctx(), &t);
        self.calendar_remove_dialog(ui.ctx(), &t);
        self.data_move_dialog(ui.ctx(), &t);
        self.filter_dialog(ui.ctx(), &t);
        self.event_dialogs(ui.ctx(), &t);
        self.task_dialogs(ui.ctx(), &t);
        let logins: Vec<(u64, String)> = self.accounts.iter().map(|v| (v.serial, v.account.address().to_owned())).collect();
        let added: Vec<String> = self.settings.calendars.iter().map(|c| c.url.clone()).collect();
        if let Some(action) = books::add_dialog(ui.ctx(), &t, &mut self.add_calendar, &added.iter().map(String::as_str).collect::<Vec<_>>(), &calendars::CALENDARS, &logins) {
            match action {
                books::BookAction::Find => self.find_calendars(),
                books::BookAction::Login(serial) => self.add_calendar = Some(self.dav_login(serial)),
                books::BookAction::Add(chosen) => self.calendar_action(calendars::CalendarAction::Added(chosen)),
                _ => {}
            }
        }
        let added: Vec<String> = self.settings.address_books.iter().map(|b| b.url.clone()).collect();
        if let Some(action) = books::add_dialog(ui.ctx(), &t, &mut self.add_book, &added.iter().map(String::as_str).collect::<Vec<_>>(), &books::BOOKS, &logins) {
            self.book_action(action);
        }
        if let Some(action) = encryption::dialogs(ui.ctx(), &t, &mut self.key_dialogs) {
            self.key_action(action);
        }
        self.unsubscribe_dialog(ui.ctx(), &t);
        self.assistant_dialog(ui.ctx(), &t);
        self.palette_window(ui.ctx(), &t);
        self.toast(ui.ctx(), &t);
        self.reminders_panel(ui.ctx(), &t);
        self.block_dialog(ui.ctx(), &t);
        if let Some(code) = security::recovery_dialog(ui.ctx(), &t, &mut self.security) {
            self.save_recovery(code);
        }
        if self.locked()
            && let Some(request) = security::unlock_prompt(ui.ctx(), &t, &mut self.security, self.unlocking, self.vault.mode(), self.vault.has_recovery())
        {
            self.run_vault(request, ui.ctx());
        }
        if self.query != self.searched {
            self.run_search();
        }
        self.drop_files_on_the_app(ui.ctx(), &t);
        self.compose_window(ui.ctx(), &t);
        self.closing_dialog(ui.ctx(), &t);
        slow.mark("dialogs");
        // What asked for the next frame, for the log: something animating, or a background task.
        let causes: Vec<String> = ui.ctx().repaint_causes().iter().map(|c| format!("{}:{} {}", c.file.rsplit('/').next().unwrap_or(c.file), c.line, c.reason)).collect();
        if !causes.is_empty() {
            slow.2 = format!("; repaint asked by {}", causes.join(", "));
        }
        if add {
            self.form = Some(NewAccount::default());
        }
    }
}

/// Verdicts as the archive keeps them.
fn kept(verdicts: &std::collections::HashMap<MessageId, screen::Screened>) -> Vec<(MessageId, String)> {
    verdicts.iter().filter_map(|(id, v)| Some((*id, serde_json::to_string(v).ok()?))).collect()
}

/// The menu of a folder in the sidebar. Only the Inbox is checked for spam, so the check is offered
/// there and explained elsewhere; the Spam folder can be emptied.
/// The name of a folder that can be emptied: Spam and Trash.
/// The usual name of the folder with `role`, as the rows of every account's folders show it.
fn role_title(role: Role) -> &'static str {
    match role {
        Role::Inbox => "Inbox",
        Role::Starred => "Starred",
        Role::Drafts => "Drafts",
        Role::Sent => "Sent",
        Role::Archive => "Archive",
        Role::Junk => "Spam",
        Role::Trash => "Trash",
        Role::Other => "Folder",
    }
}

fn emptied(role: Role) -> Option<&'static str> {
    match role {
        Role::Junk => Some("Spam"),
        Role::Trash => Some("Trash"),
        _ => None,
    }
}

/// The right-click menu of a folder, for what only some roles have (emptying Trash or Spam, checking the
/// Inbox for spam); `count`: how many of its messages are listed here, how many the
/// server says it holds, and how many folders are inside it (those in the trash go when it is emptied).
fn folder_menu(ui: &mut egui::Ui, role: Role, count: (usize, u32, usize), holding: bool, recheck: &mut Option<(u64, usize)>, empty: &mut Option<(u64, usize)>, folder: (u64, usize)) {
    if let Some(name) = emptied(role) {
        // Only what is listed is erased, never mail the user has not seen.
        let why = match count {
            (0, 0, 0) => format!("{name} is empty"),
            (0, _, 0) => format!("Open {name} first: only the messages listed there are erased"),
            _ => String::new(),
        };
        let what = if role == Role::Trash { "Delete every message and folder in Trash for good" } else { "Delete every message in Spam for good" };
        let button = ui.add_enabled(why.is_empty(), egui::Button::new(format!("Empty {name}…")));
        if button.on_hover_text(what).on_disabled_hover_text(why).clicked() {
            *empty = Some(folder);
            ui.close();
        }
    }
    // Only the Inbox is checked for spam.
    if role != Role::Inbox {
        return;
    }
    let why = (!holding).then_some("Holding suspicious mail is turned off in Settings");
    let check = ui.add_enabled(why.is_none(), egui::Button::new("Check all mail for spam"));
    let check = match why {
        Some(why) => check.on_disabled_hover_text(why),
        None => check.on_hover_text("Check every message again, not only new ones, and work out again who you know"),
    };
    if check.clicked() {
        *recheck = Some(folder);
        ui.close();
    }
}

/// Puts the standard label `$label<n>` in a message's labels, or takes it out.
/// The query with each `label:` naming a label as the user knows it ("label:work", "label:\"to do\"")
/// turned into the keyword the messages carry, which is what the archive and the server look for.
fn label_keywords(query: &str) -> String {
    let labels = theme::labels();
    beavermail_store::tokens(query)
        .into_iter()
        .map(|token| match token.split_once(':') {
            Some(("label", v)) => match labels.iter().find(|(keyword, name, _)| name.eq_ignore_ascii_case(v) || keyword.eq_ignore_ascii_case(v)) {
                Some((keyword, ..)) => format!("label:{keyword}"),
                None => search_form::quoted(&token),
            },
            _ => search_form::quoted(&token),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn set_label(labels: &mut Vec<String>, keyword: &str, on: bool) {
    labels.retain(|l| l != keyword);
    if on {
        labels.push(keyword.to_owned());
    }
}

/// The bytes of an attachment, through the mail source (a function so tasks can call it without a method).
async fn source_attachment(source: &ImapSource, id: MessageId, index: u32) -> Result<(String, Vec<u8>), MailError> {
    source.attachment(id, index).await
}

/// A button label with its shortcut letter (the one at `at`) underlined.
fn accelerated(label: &str, at: usize, color: egui::Color32) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let font = egui::FontId::proportional(14.0);
    for (i, c) in label.chars().enumerate() {
        let underline = if i == at { egui::Stroke::new(1.0, color) } else { egui::Stroke::NONE };
        job.append(&c.to_string(), 0.0, egui::text::TextFormat { font_id: font.clone(), color, underline, ..Default::default() });
    }
    job
}

/// What the sender and spam checks know of each account, by account key. Loading it trains the spam
/// model, half a second on a big mailbox, so it is kept: until a mark or an example changes it, or new
/// mail is checked, which loads it afresh. After a few minutes it is loaded again in the background
/// while the old one still serves.
#[derive(Clone, Default)]
struct KnownCache(Arc<std::sync::Mutex<std::collections::HashMap<String, KnownAt>>>);

/// What an account knew, when it was loaded, and the marks it was loaded with.
type KnownAt = (std::time::Instant, u64, Arc<screen::Known>);

impl KnownCache {
    const FOR: std::time::Duration = std::time::Duration::from_secs(300);

    fn marks(settings: &Settings) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        settings.marked.hash(&mut hasher);
        hasher.finish()
    }

    fn get(&self, archive: &Arc<Store>, account: &Account, own: &[String], settings: &Settings) -> Result<Arc<screen::Known>, MailError> {
        let marks = Self::marks(settings);
        let kept = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&account.key()).filter(|(_, m, _)| *m == marks).map(|(at, _, k)| (*at, k.clone()));
        let Some((at, known)) = kept else { return self.load(archive, account, own, settings) };
        if at.elapsed() > Self::FOR {
            // Marked fresh at once, so only one reload runs.
            if let Some(entry) = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get_mut(&account.key()) {
                entry.0 = std::time::Instant::now();
            }
            let (cache, archive, account, own, settings) = (self.clone(), archive.clone(), account.clone(), own.to_vec(), settings.clone());
            std::thread::spawn(move || cache.load(&archive, &account, &own, &settings));
        }
        Ok(known)
    }

    fn load(&self, archive: &Store, account: &Account, own: &[String], settings: &Settings) -> Result<Arc<screen::Known>, MailError> {
        let known = Arc::new(screen::Known::load(archive, account, own, settings)?);
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(account.key(), (std::time::Instant::now(), Self::marks(settings), known.clone()));
        Ok(known)
    }

    /// After an example was kept or forgotten: loaded again when next needed.
    fn forget(&self) {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }
}

/// Set when the app closes to start again, as after choosing a new data folder.
static RESTART: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The app, after a move of the data folder asked for in Settings, made before anything in it is open.
enum Start {
    Moving(Arc<relocate::Progress>, Receiver<Result<(), String>>),
    Ready(Box<BeaverApp>),
}

impl Start {
    fn new(ctx: egui::Context) -> Self {
        let settings = store::load_settings().unwrap_or_default();
        let (Ok(from), false) = (store::data_dir(), settings.moving_to.is_empty()) else { return Self::Ready(Box::new(BeaverApp::new(ctx))) };
        let (progress, (tx, rx)) = (Arc::new(relocate::Progress::default()), channel());
        let shared = progress.clone();
        std::thread::spawn(move || {
            let to = std::path::PathBuf::from(&settings.moving_to);
            // Saved as the folder in use once it is complete; the default place is left unnamed.
            let taken = || {
                let mut saved = store::load_settings()?;
                saved.data_folder = if store::default_data_dir().is_ok_and(|d| d == to) { String::new() } else { settings.moving_to.clone() };
                saved.moving_to.clear();
                store::save_settings(&saved)
            };
            let result = relocate::run(&from, &to, &shared, taken);
            if result.is_err() {
                // Not tried again at every start: the data stays where it was, the reason is shown.
                let _ = store::load_settings().and_then(|mut s| {
                    s.moving_to.clear();
                    store::save_settings(&s)
                });
            }
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        Self::Moving(progress, rx)
    }
}

impl eframe::App for Start {
    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        if let Self::Ready(app) = self {
            app.on_exit(gl);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if let Self::Moving(progress, rx) = self {
            if let Ok(result) = rx.try_recv() {
                let mut app = BeaverApp::new(ui.ctx().clone());
                if let Err(e) = result {
                    app.error = Some(format!("The data folder was not moved: {e}"));
                }
                *self = Self::Ready(Box::new(app));
            } else {
                // Closing now would stop the copy half way; it is started again at the next start anyway.
                if ui.ctx().input(|i| i.viewport().close_requested()) {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::CancelClose);
                }
                let t = theme::Tokens::get(ui.ctx());
                let (done, total) = (progress.done.load(std::sync::atomic::Ordering::Relaxed), progress.total.load(std::sync::atomic::Ordering::Relaxed));
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(ui.available_height() / 2.0 - 60.0);
                        ui.heading("Moving your mail");
                        ui.label(RichText::new("BeaverMail opens once everything is in the new folder.").color(t.text_dim));
                        ui.add_space(16.0);
                        let shown = if total == 0 { "Getting ready…".to_owned() } else { format!("{} of {}", relocate::amount(done), relocate::amount(total)) };
                        ui.add(egui::ProgressBar::new(done as f32 / total.max(1) as f32).desired_width(FORM_WIDTH).text(shown));
                    });
                });
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
                return;
            }
        }
        if let Self::Ready(app) = self {
            app.ui(ui, frame);
        }
    }
}

fn main() -> eframe::Result {
    diag::mark_start();
    if std::env::args().any(|a| a == "--screen-dry-run") {
        if let Err(e) = screen::dry_run() {
            eprintln!("beavermail: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    // Without a console (a Windows release build), a failure would close the app without a word: it is
    // shown in a dialog and kept in a log file.
    std::panic::set_hook(Box::new(|info| report(&format!("BeaverMail stopped because of an error:\n\n{info}"))));
    let options = || eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("BeaverMail").with_app_id("beavermail").with_inner_size([1280.0, 800.0])
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../assets/beavermail.png")).expect("the app's icon is a valid PNG")),
        // With vsync, Mesa's Wayland swap blocks the UI thread until the compositor sends a frame
        // callback, which it withholds for hidden windows; the compositor then reports the app as
        // not responding. egui only repaints on demand, so tearing is not a concern.
        glow_options: eframe::egui_glow::GlowConfiguration { vsync: false, ..Default::default() },
        ..Default::default()
    };
    let start = |options: eframe::NativeOptions| {
        eframe::run_native(
            "BeaverMail",
            options,
            Box::new(|cc| {
                egui_extras::install_image_loaders(&cc.egui_ctx);
                theme::apply(&cc.egui_ctx);
                // egui's 0.3 s is quicker than the systems' (0.4 to 0.5 s), and it is timed by frame, so a slow
                // frame after the first click could split a double click in two.
                cc.egui_ctx.options_mut(|o| o.input_options.max_double_click_delay = 0.5);
                Ok(Box::new(Start::new(cc.egui_ctx.clone())))
            }),
        )
    };
    // Windows: Direct3D first (also in software, without a graphics driver), OpenGL if that fails.
    #[cfg(windows)]
    let result = start(eframe::NativeOptions { renderer: eframe::Renderer::Wgpu, ..options() }).or_else(|_| start(options()));
    #[cfg(not(windows))]
    let result = start(options());
    if result.is_ok() && RESTART.load(std::sync::atomic::Ordering::Relaxed)
        && let Err(e) = std::env::current_exe().and_then(|exe| std::process::Command::new(exe).args(std::env::args_os().skip(1)).spawn())
    {
        report(&format!("BeaverMail could not start again: {e}\n\nStart it again to move the data folder."));
    }
    if let Err(e) = &result {
        report(&format!("BeaverMail could not open its window:\n\n{e}\n\nThe graphics driver may lack OpenGL 2 (a virtual machine or a remote desktop often does)."));
    }
    result
}

/// Tells the user why the app stopped: on standard error, in `beavermail-error.log` in the app's data
/// folder, and in a dialog, which is the only one of the three seen without a console.
fn report(text: &str) {
    eprintln!("{text}");
    let log = store::data_dir().map(|dir| dir.join("beavermail-error.log"));
    let saved = log.as_ref().ok().and_then(|path| {
        std::fs::create_dir_all(path.parent()?).ok()?;
        std::fs::write(path, format!("{}\n{text}\n", chrono::Local::now())).ok()?;
        Some(path.display().to_string())
    });
    let text = match saved {
        Some(path) => format!("{text}\n\nAlso written to {path}"),
        None => text.to_owned(),
    };
    rfd::MessageDialog::new().set_level(rfd::MessageLevel::Error).set_title("BeaverMail").set_description(&text).show();
}

/// `rows` in the order of `sort`, pinned ones first; `info` gives a row's message and its date (a
/// conversation's latest). Between equals, newest first.
fn ordered<T>(rows: Vec<T>, sort: Sort, info: impl Fn(&T) -> (&MessageSummary, i64)) -> Vec<T> {
    let text = |m: &MessageSummary| match sort.by {
        SortBy::Date => String::new(),
        SortBy::From => if m.from.trim().is_empty() { m.address.to_lowercase() } else { m.from.trim().to_lowercase() },
        SortBy::Subject => threads::subject_key(&m.subject),
    };
    let mut keyed: Vec<((bool, String, i64), T)> = rows.into_iter().map(|row| {
        let (m, time) = info(&row);
        ((!m.pinned, text(m), time), row)
    }).collect();
    keyed.sort_by(|(a, _), (b, _)| {
        let by = if sort.by == SortBy::Date { a.2.cmp(&b.2) } else { a.1.cmp(&b.1) };
        a.0.cmp(&b.0).then(if sort.ascending { by } else { by.reverse() }).then(b.2.cmp(&a.2))
    });
    keyed.into_iter().map(|(_, row)| row).collect()
}

/// The messages from `anchor` to `to` in list order `ids`, `anchor` first (where the next range starts).
fn range(ids: &[MessageId], anchor: MessageId, to: MessageId) -> Option<Vec<MessageId>> {
    let (a, b) = (ids.iter().position(|i| *i == anchor)?, ids.iter().position(|i| *i == to)?);
    let mut range: Vec<MessageId> = ids[a.min(b)..=a.max(b)].iter().copied().filter(|i| *i != anchor).collect();
    range.insert(0, anchor);
    Some(range)
}

/// Where closing a message tab goes: the section it was opened from while its tab is open, else the
/// mail's list.
fn back_from_message(from: Option<Section>, open: &[Section]) -> BarTab {
    from.filter(|s| open.contains(s)).map_or(BarTab::Mail, BarTab::Section)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_message_goes_back_where_it_was_opened_from() {
        assert!(back_from_message(None, &[Section::Contacts]) == BarTab::Mail, "from the list: back to it, not to the tab before");
        assert!(back_from_message(Some(Section::Contacts), &[Section::Calendar, Section::Contacts]) == BarTab::Section(Section::Contacts));
        assert!(back_from_message(Some(Section::Contacts), &[Section::Calendar]) == BarTab::Mail, "its section closed since");
    }

    #[test]
    fn what_an_account_knows_is_loaded_again_only_when_its_marks_change() {
        let archive = Arc::new(Store::in_memory().unwrap());
        let server = Server { host: "mail.example.org".into(), port: 993, tls: Tls::Tls };
        let account = Account { name: "Ada".into(), user: "ada@example.org".into(), email: String::new(), imap: server.clone(), smtp: server, save_sent: true, keep: Keep::default(), signature: String::new(), smtp_user: None, archive: String::new(), archive_by_year: false, quota_warning: 90, aliases: Vec::new(), hidden_folders: Vec::new() };
        let (cache, mut settings) = (KnownCache::default(), Settings::default());
        let first = cache.get(&archive, &account, &[], &settings).unwrap();
        assert!(Arc::ptr_eq(&first, &cache.get(&archive, &account, &[], &settings).unwrap()), "kept");
        settings.set_mark("bob@example.com", Some(false));
        let marked = cache.get(&archive, &account, &[], &settings).unwrap();
        assert!(!Arc::ptr_eq(&first, &marked), "a new mark loads it again");
        cache.forget();
        assert!(!Arc::ptr_eq(&marked, &cache.get(&archive, &account, &[], &settings).unwrap()), "forgotten after an example");
    }

    #[test]
    fn find_in_source_ignores_case_and_keeps_each_matchs_place() {
        let lines: Vec<String> = ["Subject: Hello", "hello HELLO", "Ünïcode hello"].iter().map(|l| (*l).to_owned()).collect();
        assert_eq!(find_hits(&lines, "hello"), [(0, 9, 14), (1, 0, 5), (1, 6, 11), (2, 10, 15)]);
        assert_eq!(&lines[2][10..15], "hello", "a byte position, past letters of two bytes");
        assert!(find_hits(&lines, "").is_empty());
        assert!(find_hits(&lines, "absent").is_empty());
    }

    #[test]
    fn someone_in_two_address_books_shows_in_both_marked() {
        let store = Store::in_memory().unwrap();
        let book = |name: &str, url: &str| beavermail_core::AddressBook { name: name.into(), url: url.into(), user: "ada".into(), default: false, read_only: false };
        let books = [book("Contacts", "https://cloud.example.org/c/"), book("Contacts", "https://google.example.com/g/"), book("On this computer", beavermail_core::AddressBook::LOCAL)];
        for (b, uid, name, email) in [(&books[0], "1", "Bob Brown", "bob@y.org"), (&books[1], "2", "Bob Brown", "bob@y.org"), (&books[2], "3", "Dora", "dora@z.org")] {
            let text = beavermail_carddav::vcard::new_card(uid, name, &[email.into()], "");
            store.add_card(&b.url, &beavermail_carddav::new_href(&b.url, uid), &text, &beavermail_carddav::fields(&text)).unwrap();
        }
        let all = people(&store);
        assert_eq!(all.len(), 3);
        let lines: Vec<(String, String)> = all.iter().map(|p| p.lines(&books, true)).collect();
        assert_eq!(lines[0], ("Bob Brown".to_owned(), "bob@y.org  ·  Contacts (cloud.example.org)  ·  also in Contacts (google.example.com)".to_owned()));
        assert_eq!(lines[2], ("Dora".to_owned(), "dora@z.org  ·  On this computer".to_owned()));
        assert_eq!(all[1].lines(&books, false).1, "bob@y.org  ·  also in Contacts (cloud.example.org)", "in one address book, only the others are named");
    }

    #[test]
    fn contacts_saved_here_become_cards_of_the_local_address_book() {
        let store = Store::in_memory().unwrap();
        store.save_contact("dora@z.org", "Dora", "Met at the fair").unwrap();
        store.save_contact("bob@y.org", "Bob", "").unwrap();
        let text = beavermail_carddav::vcard::new_card("1", "Bob Brown", &["bob@y.org".into()], "");
        store.add_card("https://cloud.example.org/c/", "/c/1.vcf", &text, &beavermail_carddav::fields(&text)).unwrap();
        move_saved_contacts(&store).unwrap();
        let dora = store.card_with_email("dora@z.org").unwrap().unwrap();
        assert_eq!((dora.book.as_str(), dora.name.as_str(), dora.note.as_str()), (beavermail_core::AddressBook::LOCAL, "Dora", "Met at the fair"));
        assert_eq!(store.card_with_email("bob@y.org").unwrap().unwrap().book, "https://cloud.example.org/c/", "the card already there stays the one");
        assert_eq!(store.saved_contacts().unwrap().len(), 1, "only Bob, as he was");
        move_saved_contacts(&store).unwrap();
        assert_eq!(store.address_book().unwrap().len(), 2, "moved once");
    }

    #[test]
    fn a_range_runs_either_way_from_its_anchor() {
        let ids: Vec<MessageId> = (1..=5).map(MessageId).collect();
        assert_eq!(range(&ids, MessageId(2), MessageId(4)), Some(vec![MessageId(2), MessageId(3), MessageId(4)]));
        assert_eq!(range(&ids, MessageId(4), MessageId(2)), Some(vec![MessageId(4), MessageId(2), MessageId(3)]));
        assert_eq!(range(&ids, MessageId(3), MessageId(3)), Some(vec![MessageId(3)]));
        assert_eq!(range(&ids, MessageId(9), MessageId(3)), None, "an anchor no longer listed");
    }

    #[test]
    fn a_test_result_stands_only_for_the_form_it_tested() {
        let mut form = filled();
        let tested = (form.build().unwrap(), form.password.clone(), String::new());
        form.check = Some(Check { tested, answers: Some((Ok(()), Err("bad".into()))) });
        assert!(form.current_check().is_some());
        form.imap_port = "993".into();
        assert!(form.current_check().is_none(), "another port: not what was tested");
        form.imap_port = "143".into();
        form.password = "other".into();
        assert!(form.current_check().is_none(), "another password either");
    }

    #[test]
    fn the_outgoing_server_may_have_its_own_login() {
        let mut form = filled();
        assert_eq!(form.build().unwrap().smtp_login(), "ada@example.org", "the same login by default");
        form.smtp_own = true;
        assert!(form.build().is_err(), "its user is needed then");
        form.smtp_user = " relay-ada ".into();
        let account = form.build().unwrap();
        assert_eq!((account.smtp_user.as_deref(), account.smtp_login(), account.user.as_str()), (Some("relay-ada"), "relay-ada", "ada@example.org"));
        assert_eq!(NewAccount::editing(7, &account).build().unwrap(), account, "kept through an edit");
    }

    #[test]
    fn aliases_are_addresses_listed_once() {
        let mut form = filled();
        let alias = |name: &str, email: &str| beavermail_core::Alias { name: name.into(), email: email.into(), signature: String::new() };
        form.aliases = vec![alias(" Acme Support ", " info@example.org "), alias("", ""), alias("", "sales@example.org")];
        let account = form.build().unwrap();
        assert_eq!(account.aliases, [alias("Acme Support", "info@example.org"), alias("", "sales@example.org")], "trimmed, the empty row left out");
        assert_eq!(NewAccount::editing(7, &account).build().unwrap(), account, "kept through an edit");
        for wrong in [alias("", "info"), alias("", "Ada@example.org"), alias("", "SALES@example.org"), alias("Shop", ""), alias("", "Shop <shop@example.org>")] {
            form.aliases = vec![alias("", "sales@example.org"), wrong.clone()];
            assert!(form.build().is_err(), "{wrong:?}");
        }
    }

    fn filled() -> NewAccount {
        NewAccount { user: "ada@example.org".into(), password: "pw".into(), imap_host: "mail.example.org".into(), ..NewAccount::default() }
    }

    #[test]
    fn the_login_is_the_address_when_it_looks_like_one() {
        assert_eq!(filled().build().unwrap().address(), "ada@example.org");
    }

    #[test]
    fn a_plain_login_needs_an_explicit_address() {
        let mut form = filled();
        form.user = "ada".into();
        assert!(form.build().is_err());
        form.email = "ada@example.org".into();
        assert_eq!(form.build().unwrap().address(), "ada@example.org");
        form.email = "not an address".into();
        assert!(form.build().is_err());
    }

    #[test]
    fn editing_keeps_the_password_when_left_empty() {
        let account = filled().build().unwrap();
        let mut form = NewAccount::editing(7, &account);
        assert!(form.ready(), "no password needed while editing");
        assert_eq!(form.build().unwrap(), account);
        form.imap_host.clear();
        assert!(!form.ready());
    }

    #[test]
    fn a_list_is_ordered_as_its_folder_says_pinned_first() {
        let message = |id: u64, from: &str, subject: &str, timestamp: i64, pinned: bool| MessageSummary {
            id: MessageId(id),
            from: from.into(),
            address: String::new(),
            subject: subject.into(),
            preview: String::new(),
            received: String::new(),
            timestamp,
            unread: false,
            pinned,
            starred: false,
            priority: 0,
            labels: Vec::new(),
            has_attachments: false,
            message_id: String::new(),
            parents: Vec::new(),
        };
        let rows = [
            message(1, "Carol", "Re: Budget", 30, false),
            message(2, "alice", "Agenda", 10, false),
            message(3, "Bob", "Minutes", 20, false),
            message(4, "Dave", "Zebra", 5, true),
        ];
        let order = |sort: Sort| ordered(rows.iter().collect(), sort, |m| (m, m.timestamp)).iter().map(|m| m.id.0).collect::<Vec<_>>();
        assert_eq!(order(Sort::default()), [4, 1, 3, 2], "newest first");
        assert_eq!(order(Sort { by: SortBy::Date, ascending: true }), [4, 2, 3, 1], "oldest first");
        assert_eq!(order(Sort { by: SortBy::From, ascending: true }), [4, 2, 3, 1], "senders without regard to case");
        assert_eq!(order(Sort { by: SortBy::Subject, ascending: true }), [4, 2, 1, 3], "\"Re:\" left out");
        assert_eq!(order(Sort { by: SortBy::Subject, ascending: false }), [4, 3, 1, 2]);
    }

    #[test]
    fn the_list_scrolls_only_as_far_as_needed_to_show_a_row() {
        let h = views::MESSAGE_ROW_H;
        assert_eq!(reveal_offset(2, 0.0, 5.0 * h, h), None, "already in view");
        assert_eq!(reveal_offset(9, 0.0, 5.0 * h, h), Some(5.0 * h), "below: the row ends at the bottom edge");
        assert_eq!(reveal_offset(1, 4.0 * h, 5.0 * h, h), Some(h), "above: the row starts at the top edge");
    }

    #[test]
    fn a_trusted_sender_typed_by_hand_is_an_address_or_an_organisation() {
        assert_eq!(trusted_key(" Bob@Shop.Example "), Some("bob@shop.example".into()));
        assert_eq!(trusted_key("@mail.shop.example"), Some("@shop.example".into()), "the organisation, as a mark from a message");
        for bad in ["bob", "bob@", "@", "@localhost", "a b@x.org", "bob@.org"] {
            assert_eq!(trusted_key(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_folder_being_typed_after_in_is_found_and_replaced() {
        assert_eq!(typing_folder("budget in:tes"), Some((7, "tes")));
        assert_eq!(typing_folder("in:\"My fo"), Some((0, "My fo")));
        assert_eq!(typing_folder("IN:"), Some((0, "")));
        assert_eq!(typing_folder("in:tes budget"), None, "finished by a space");
        assert_eq!(typing_folder("in:\"My folder\""), None, "finished by its quote");
        assert_eq!(typing_folder("join:x"), None, "not inside a word");
        assert_eq!(typing_folder("éé in:a"), Some((5, "a")));
        assert_eq!(in_folder("budget in:inbox from:ada", "INBOX/Testing"), "budget from:ada in:INBOX/Testing ");
        assert_eq!(in_folder("in:\"Old stuff\" budget", "sent"), "budget in:sent ");
        assert_eq!(in_folder("", "Old stuff"), "in:\"Old stuff\" ");
        assert_eq!((in_word(Role::Sent, "Posta inviata").as_deref(), in_word(Role::Junk, "Bulk").as_deref()), (Some("sent"), Some("spam")), "a standard folder by what it is");
        assert_eq!(in_word(Role::Other, "Work/Clients").as_deref(), Some("Work/Clients"));
    }

    #[test]
    fn a_search_naming_its_folder_is_told_from_one_that_does_not() {
        assert!(names_folder("budget in:all") && names_folder("IN:inbox"));
        assert!(!names_folder("in: budget") && !names_folder("inbox") && !names_folder("ìn:x"));
        assert!(!names_folder("éé àà"), "a word whose third byte is inside a letter");
    }

    #[test]
    fn the_event_dialog_offers_every_calendar_named_with_its_server() {
        let calendar = |name: &str, url: &str, user: &str, read_only| beavermail_core::CalendarSource { name: name.into(), url: url.into(), user: user.into(), color: String::new(), shown: true, default: false, read_only, events: true, tasks: Some(false), tasks_default: false };
        let calendars = [
            calendar("Calendar", "https://dav.example.org/bob/cal/", "bob", false),
            calendar("Holidays", "https://dav.example.org/bob/holidays/", "bob", true),
            calendar("On this computer", beavermail_core::CalendarSource::LOCAL, "", false),
            calendar("Calendar", "https://cal.example.com/ada/cal/", "ada", false),
        ];
        let names: Vec<(String, bool)> = event_targets(&calendars).into_iter().map(|(_, n, w)| (n, w)).collect();
        assert_eq!(names, [
            ("On this computer".to_owned(), true),
            ("Calendar  ·  ada@cal.example.com".to_owned(), true),
            ("Calendar  ·  bob@dav.example.org".to_owned(), true),
            ("Holidays  ·  bob@dav.example.org".to_owned(), false),
        ]);
        let alone = [calendar("Calendar", "https://dav.example.org/bob/cal/", "bob", false)];
        assert_eq!(event_targets(&alone)[0].1, "Calendar", "one server: the name alone");
    }

    #[test]
    fn an_account_page_knows_when_it_has_unsaved_changes() {
        let account = filled().build().unwrap();
        let mut form = NewAccount::editing(7, &account);
        assert!(!form.changed(&account), "a page just opened has nothing to save");
        form.signature = "Ada".into();
        assert!(form.changed(&account));
        let mut form = NewAccount::editing(7, &account);
        form.password = "new".into();
        assert!(form.changed(&account), "a new password is a change");
        let mut form = NewAccount::editing(7, &account);
        form.imap_port = "not a port".into();
        assert!(form.changed(&account), "an invalid form is never dropped silently");
    }
}
