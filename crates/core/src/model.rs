// SPDX-License-Identifier: AGPL-3.0-only

//! Plain data types shared by every layer.

use serde::{Deserialize, Serialize};

/// Stable identifier of a message within one source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct MessageId(pub u64);

/// What a folder is for, when the UI must treat it specially.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Inbox,
    Starred,
    Drafts,
    Sent,
    Archive,
    Junk,
    Trash,
    Other,
}

/// A folder of messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mailbox {
    pub name: String,
    pub unread: u32,
    pub role: Role,
    /// Messages in the folder on the server, as of the last time it was listed; 0 until then.
    pub total: u32,
    /// Messages of the folder whose file is stored on this computer.
    pub stored: u32,
    /// The server's separator between this folder and those inside it ("/" or "."), when known.
    pub delimiter: Option<char>,
}

/// What the message list needs to show a row. The body is loaded separately.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageSummary {
    pub id: MessageId,
    pub from: String,
    /// The sender's address, empty when the message has none.
    pub address: String,
    pub subject: String,
    pub preview: String,
    /// Display text of the date.
    pub received: String,
    /// Seconds since the Unix epoch, for ordering; 0 when the message has no valid date.
    pub timestamp: i64,
    pub unread: bool,
    /// Pinned to the top of its folder: the `$Pinned` keyword on the server, or only here where the
    /// server takes no keywords of its own.
    pub pinned: bool,
    /// Flagged on the server (`\Flagged`: a star or flag set in any client); shown, it does not reorder.
    pub starred: bool,
    /// What the sender marked it as: 1 high, -1 low, 0 neither (`X-Priority`, `Importance`).
    pub priority: i8,
    /// Its labels, as IMAP keywords: the standard `$label1`… or names of the user's own.
    pub labels: Vec<String>,
    /// The message looks like it carries attachments (a `multipart/mixed` body).
    pub has_attachments: bool,
    /// The `Message-ID` header without angle brackets; empty when the message has none.
    pub message_id: String,
    /// The messages it answers, from `In-Reply-To` and `References`, without angle brackets: what
    /// groups it into a conversation.
    pub parents: Vec<String>,
}

/// What one synchronisation of a folder did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// Older messages on the server that are not in the archive yet (an estimate).
    pub remaining: u32,
    /// The account's space on the server, asked with each sync of the Inbox: `None` for other folders,
    /// and for a server that sets no limit (or does not tell).
    pub quota: Option<Quota>,
}

/// How much of its limits on the server an account uses (IMAP QUOTA, RFC 9208).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Quota {
    /// Space as (used, limit), in KiB.
    pub storage: Option<(u64, u64)>,
    /// Number of messages as (used, limit).
    pub messages: Option<(u64, u64)>,
}

impl Quota {
    /// The share of the fuller of the two limits that is used, in percent.
    pub fn percent(&self) -> u64 {
        [self.storage, self.messages].into_iter().flatten().filter(|(_, limit)| *limit > 0).map(|(used, limit)| used.saturating_mul(100) / limit).max().unwrap_or(0)
    }
}

/// A file attached to a message. The bytes stay in the message file until asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    /// Position among the message's attachments; the key to fetch the bytes.
    pub index: u32,
    /// The name the sender gave it, or a made-up one. Untrusted: it is a hint, not a path.
    pub name: String,
    pub mime: String,
    pub size: u64,
}

/// A picture the message carries and its HTML shows in the text, through a `cid:` address (RFC 2392).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Embedded {
    /// Its `Content-ID`, without angle brackets: what [`content_id`] reads from the address.
    pub cid: String,
    pub file: Attachment,
    pub bytes: std::sync::Arc<[u8]>,
}

/// The `Content-ID` a `cid:` address names; `None` for any other address.
pub fn content_id(url: &str) -> Option<String> {
    let url = url.trim();
    url.get(..4).filter(|scheme| scheme.eq_ignore_ascii_case("cid:")).map(|_| percent_decode(&url[4..]))
}

/// The text of a piece of a URL, its `%40` and the like decoded.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match (bytes[i], bytes.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok())) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A message found by a search, with the folder it is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub message: MessageSummary,
    pub folder: String,
}

/// What opening a message needs beyond its summary: text, recipients and threading headers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageBody {
    /// Plain text; the text conversion of the HTML when the message has no plain part.
    pub text: String,
    /// "Name <address>" or a bare address, as shown to the user.
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub reply_to: Vec<String>,
    /// Without angle brackets, as in the header value; empty when absent.
    pub message_id: String,
    pub references: Vec<String>,
    /// The `text/html` part, only when the message really has one. Untrusted: never run it.
    pub html: Option<String>,
    pub attachments: Vec<Attachment>,
    /// The pictures `html` shows in the text; also in `attachments` when the sender marked them so.
    pub embedded: Vec<Embedded>,
    /// The `Authentication-Results` headers (RFC 8601), topmost first. Who wrote each is untrusted until
    /// its `server` is checked against the account's own server.
    pub auth: Vec<AuthResult>,
    /// A header says the server's spam filter flagged the message.
    pub spam: bool,
    /// The rules the server's spam filter reports as hit (SpamAssassin names, such as `SPF_FAIL`).
    /// Anyone can write these headers, so they may only raise suspicion, never lower it.
    pub spam_tests: Vec<String>,
    /// The `List-Unsubscribe` links (RFC 2369), `https:` and `mailto:` only, in the sender's order.
    pub unsubscribe: Vec<String>,
    /// `List-Unsubscribe-Post: List-Unsubscribe=One-Click` (RFC 8058): an `https` link takes a POST, with no
    /// page to visit. Anyone can write the header, so it counts only for a sender the server verified.
    pub one_click: bool,
    /// The message is signed, and what its signature says.
    pub signature: Option<Signature>,
    /// The message was encrypted, and what became of it. Opened, the text and attachments above are
    /// the decrypted ones, which are never stored nor indexed.
    pub encryption: Option<Encryption>,
    /// Its calendar part (`text/calendar`, an invitation, a cancellation, an answer), as iCalendar text.
    pub calendar: Option<String>,
}

impl MessageBody {
    /// Every file the message carries: its attachments, then the pictures shown only in the text.
    pub fn files(&self) -> impl Iterator<Item = &Attachment> {
        let shown = self.embedded.iter().map(|e| &e.file).filter(|f| self.attachments.iter().all(|a| a.index != f.index));
        self.attachments.iter().chain(shown)
    }
}

/// What became of an encrypted message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Encryption {
    /// Decrypted with one of the user's keys.
    Opened(SignedWith),
    /// None of the user's keys opens it.
    NoKey(SignedWith),
    Failed(SignedWith, String),
}

/// How a message was signed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignedWith {
    Smime,
    OpenPgp,
}

/// What a signature says about the message carrying it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignatureCheck {
    /// It holds: made by `signer` (an address), vouched for by `by` (an authority, or a key).
    Valid { signer: String, by: String },
    /// It holds, but was made by someone other than the sender.
    NotSender { signer: String },
    /// It holds only with a key the message brought, while the sender used another key before.
    KeyChanged { signer: String },
    /// Made with a key not known here; `key` is its id.
    UnknownKey { key: String },
    /// The message was changed after it was signed.
    Changed,
    /// It cannot vouch for anyone: why.
    Untrusted(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    pub kind: SignedWith,
    pub check: SignatureCheck,
}

/// One `Authentication-Results` header: the server that wrote it and the checks it reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuthResult {
    /// The `authserv-id`: the host that made the checks.
    pub server: String,
    pub checks: Vec<AuthCheck>,
}

/// "dkim=pass header.d=example.org": method and result in lower case, and the domain the check was about.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuthCheck {
    pub method: String,
    pub result: String,
    pub domain: String,
}

/// Transport security of a mail server connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tls {
    /// Plain text. Only for a local test server.
    None,
    /// Plain connection upgraded with STARTTLS (usually IMAP 143, SMTP 587).
    StartTls,
    /// TLS from the first byte (usually IMAP 993, SMTP 465).
    Tls,
}

/// Where and how to reach one mail server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub host: String,
    pub port: u16,
    pub tls: Tls,
}

/// A mail account's settings. The password is a secret and is never part of this type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// The user's name as recipients see it beside the address, in From; may be empty. The account
    /// itself is shown by its address.
    pub name: String,
    /// Login name, for IMAP and, unless `smtp_user` says otherwise, SMTP. Often, but not always, the email address.
    pub user: String,
    /// The address mail is sent from. Empty in files written before this field existed.
    #[serde(default)]
    pub email: String,
    pub imap: Server,
    pub smtp: Server,
    /// Keep a copy of sent messages in the Sent folder. Turn off for providers that do it themselves.
    #[serde(default = "yes")]
    pub save_sent: bool,
    /// How much of the mailbox is downloaded for offline use.
    #[serde(default)]
    pub keep: Keep,
    /// Text added under new messages, replies and forwards; empty for none.
    #[serde(default)]
    pub signature: String,
    /// The outgoing server's own login, when it is not the incoming one's; its password is kept apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smtp_user: Option<String>,
    /// Where Archive moves messages: a folder by its name on the server, or empty for the one the
    /// server marks as the archive.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub archive: String,
    /// Archive into a folder for each year inside it ("Archive/2026"), by the message's date.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archive_by_year: bool,
    /// Warn when the server's space for the account is this full, in percent; 0 never warns.
    #[serde(default = "quota_warning")]
    pub quota_warning: u8,
    /// Other addresses the account may send from (aliases), as the server allows them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<Alias>,
    /// Server folders not shown nor synced here, by full name; their subfolders go with them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_folders: Vec<String>,
}

/// Another address an account sends from, with its own name and signature.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alias {
    /// Shown beside the address; empty for the account's name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub email: String,
    /// Empty for the account's signature.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub signature: String,
}

/// An address book synced over CardDAV: a source of its own, apart from the mail accounts (contacts
/// may live on another server than mail, or with no mail account at all); or the one kept on this
/// computer only ([`AddressBook::LOCAL`] as its URL).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressBook {
    /// As the server names it ("Personal", "Contacts").
    pub name: String,
    /// The address book's own URL (a collection).
    pub url: String,
    pub user: String,
    /// Contacts added in BeaverMail go to this one.
    #[serde(default)]
    pub default: bool,
    /// The server makes it and lets nobody write to it (people recently written to, its users):
    /// read, never written, never the default.
    #[serde(default)]
    pub read_only: bool,
}

impl AddressBook {
    /// The URL that stands for the address book on this computer, never synced.
    pub const LOCAL: &'static str = "local:";

    pub fn is_local(&self) -> bool {
        self.url == Self::LOCAL
    }
}

/// A calendar: one synced over CalDAV, a source of its own as address books are, or the one kept on
/// this computer only ([`CalendarSource::LOCAL`] as its URL).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarSource {
    /// As the server names it ("Work", "Family").
    pub name: String,
    /// The calendar's own URL (a collection).
    pub url: String,
    #[serde(default)]
    pub user: String,
    /// `#RRGGBB`, from the server or chosen here; empty for the app's own.
    #[serde(default)]
    pub color: String,
    /// Its events show in the views.
    #[serde(default = "shown")]
    pub shown: bool,
    /// Accepted invitations go to this one.
    #[serde(default)]
    pub default: bool,
    /// Nothing can be written there (shared read-only, a subscription).
    #[serde(default)]
    pub read_only: bool,
    /// It takes events: false for a list of tasks only.
    #[serde(default = "shown")]
    pub events: bool,
    /// It takes tasks; `None` for one added before tasks were read here, until its server is asked.
    #[serde(default)]
    pub tasks: Option<bool>,
    /// Tasks made here go to this list.
    #[serde(default)]
    pub tasks_default: bool,
}

impl CalendarSource {
    /// The URL that stands for the calendar on this computer.
    pub const LOCAL: &'static str = "local:";

    pub fn is_local(&self) -> bool {
        self.url == Self::LOCAL
    }
}

fn shown() -> bool {
    true
}

/// `text` with letters and digits styled by other code points written plainly: the bold, italic,
/// script and other "mathematical" letters (𝗔𝗖𝗠𝗘) and the full-width ones (ＡＣＭＥ), which senders
/// use to make a name stand out and to get it past filters looking for it, and which fonts often lack.
/// shortcut: the mathematical Greek letters stay as they are; add them if spam starts using them.
pub fn plain_letters(text: &str) -> std::borrow::Cow<'_, str> {
    let plain = |c: char| -> Option<char> {
        let n = c as u32;
        let letter = |i: u32| char::from_u32(if i < 26 { 'A' as u32 + i } else { 'a' as u32 + i - 26 });
        match n {
            // Thirteen styles of A to Z then a to z, from bold to monospace.
            0x1D400..=0x1D6A3 => letter((n - 0x1D400) % 52),
            0x1D6A4 => Some('i'),
            0x1D6A5 => Some('j'),
            // Five styles of 0 to 9.
            0x1D7CE..=0x1D7FF => char::from_u32('0' as u32 + (n - 0x1D7CE) % 10),
            0xFF10..=0xFF19 => char::from_u32('0' as u32 + n - 0xFF10),
            0xFF21..=0xFF3A => letter(n - 0xFF21),
            0xFF41..=0xFF5A => letter(n - 0xFF41 + 26),
            _ => None,
        }
    };
    if text.chars().all(|c| plain(c).is_none()) {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(text.chars().map(|c| plain(c).unwrap_or(c)).collect())
}

/// "Ada Lovelace <ada@x.org>" as an item of an address list: the name quoted when it has a character
/// that would cut it short (a comma, a colon, parentheses, an @…), the address alone when there is no
/// name or the name is the address.
pub fn address_text(name: &str, address: &str) -> String {
    let (name, address) = (name.trim(), address.trim());
    if name.is_empty() || name.eq_ignore_ascii_case(address) {
        return address.to_owned();
    }
    if name.contains(['(', ')', '<', '>', '[', ']', ':', ';', '@', '\\', ',', '.', '"']) {
        format!("\"{}\" <{address}>", name.replace(['"', '\\'], ""))
    } else {
        format!("{name} <{address}>")
    }
}

/// How much mail is kept on this computer. Headers and flags are always synchronised.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Keep {
    /// Every message.
    All,
    /// Messages of the last 12 months.
    Year,
    /// Messages of the last 30 days.
    #[default]
    Month,
    /// Only messages that were opened.
    Opened,
}

impl Keep {
    /// The oldest date (seconds since the Unix epoch) to download at `now`, or `None` for nothing.
    pub fn since(self, now: i64) -> Option<i64> {
        const DAY: i64 = 86_400;
        match self {
            Self::All => Some(i64::MIN),
            Self::Year => Some(now - 365 * DAY),
            Self::Month => Some(now - 30 * DAY),
            Self::Opened => None,
        }
    }
}

/// Progress of the background download of one account, shared with the window that shows it.
#[derive(Debug, Default)]
pub struct Progress {
    /// Messages to download, known once the folders are synchronised.
    pub total: std::sync::atomic::AtomicU32,
    pub done: std::sync::atomic::AtomicU32,
    /// A download is running (set by whoever starts it).
    pub running: std::sync::atomic::AtomicBool,
    /// The user paused it; the worker waits.
    pub paused: std::sync::atomic::AtomicBool,
    /// Stop as soon as possible (the account was removed or changed).
    pub cancel: std::sync::atomic::AtomicBool,
    /// What it is doing now, for the status bar.
    pub activity: std::sync::Mutex<String>,
}

impl Progress {
    pub fn set_activity(&self, text: impl Into<String>) {
        *self.activity.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = text.into();
    }

    pub fn activity(&self) -> String {
        self.activity.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
}

impl Account {
    /// The folders on this computer, shown as an account without a server; its key, `@local`, is one
    /// no real account has (their user is never empty).
    pub fn local() -> Self {
        let none = Server { host: "local".to_owned(), port: 0, tls: Tls::Tls };
        Self { name: String::new(), user: String::new(), email: String::new(), imap: none.clone(), smtp: none, save_sent: false, keep: Keep::default(), signature: String::new(), smtp_user: None, archive: String::new(), archive_by_year: false, quota_warning: 0, aliases: Vec::new(), hidden_folders: Vec::new() }
    }

    /// The address to send from: the configured one, else the login name.
    pub fn address(&self) -> &str {
        if self.email.trim().is_empty() { &self.user } else { self.email.trim() }
    }

    /// The name recipients see beside the address: none when `name` is empty or only an address or
    /// the login (what earlier versions filled in when it was left empty).
    pub fn sender_name(&self) -> Option<&str> {
        let name = self.name.trim();
        (!name.is_empty() && !name.contains('@') && !name.eq_ignore_ascii_case(self.user.trim())).then_some(name)
    }

    /// The From of messages sent from this account: "\"Ada Lovelace\" <ada@example.org>", or the address alone.
    pub fn sender(&self) -> String {
        self.sender_as("")
    }

    /// The From for sending as `alias`, one of [`Account::aliases`]; any other value (empty, or an
    /// alias since removed) sends from the account's own address.
    pub fn sender_as(&self, alias: &str) -> String {
        let found = self.alias(alias);
        let address = found.map_or(self.address(), |a| a.email.as_str());
        let name = found.map(|a| a.name.trim()).filter(|n| !n.is_empty()).or(self.sender_name());
        match name {
            // Quoted, so a comma or a dot in the name stays part of it; quotes inside would end it early.
            Some(name) => format!("\"{}\" <{}>", name.replace(['"', '\\'], ""), address),
            None => address.to_owned(),
        }
    }

    /// The alias with address `email`, if the account has one.
    pub fn alias(&self, email: &str) -> Option<&Alias> {
        self.aliases.iter().find(|a| !email.trim().is_empty() && a.email.eq_ignore_ascii_case(email.trim()))
    }

    /// The signature for mail sent as `alias`: its own, else the account's.
    pub fn signature_for(&self, alias: &str) -> &str {
        self.alias(alias).map(|a| a.signature.as_str()).filter(|s| !s.trim().is_empty()).unwrap_or(&self.signature)
    }

    /// The login for the outgoing server.
    pub fn smtp_login(&self) -> &str {
        self.smtp_user.as_deref().unwrap_or(&self.user)
    }

    /// Stable identity of the account: also the key of its secret in the credential store.
    pub fn key(&self) -> String {
        format!("{}@{}", self.user, self.imap.host)
    }
}

/// A file to send with a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutgoingFile {
    /// The name the recipient sees.
    pub name: String,
    /// "type/subtype", e.g. "application/pdf".
    pub mime: String,
    pub data: Vec<u8>,
}

/// A message to send. Addresses are free text until the sender parses them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outgoing {
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    /// Blind copies: they get the message, and no other recipient sees them.
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    /// `Message-ID` of the message being answered, without angle brackets.
    pub in_reply_to: Option<String>,
    /// Message-IDs of the thread so far, oldest first, without angle brackets.
    pub references: Vec<String>,
    pub attachments: Vec<OutgoingFile>,
    /// `body` is Markdown: it is sent as is for the plain-text part, plus a rendered HTML part.
    pub rich: bool,
    /// The sender's OpenPGP public key, handed out in an `Autocrypt:` header.
    pub autocrypt: Option<Vec<u8>>,
    /// Encrypt with OpenPGP before sending.
    pub seal: Option<Seal>,
    /// An iTIP message (RFC 6047) sent beside the text, as `text/calendar` with the method it says
    /// (an answer to an invitation).
    pub calendar: Option<String>,
}

/// How to encrypt a message, signed inside by the sender, who also gets a copy they can read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seal {
    /// With the sender's OpenPGP secret key; to the keys of To and Cc, and of Bcc without naming them.
    OpenPgp { secret: Vec<u8>, to: Vec<Vec<u8>>, bcc: Vec<Vec<u8>> },
    /// With the sender's certificate and key (as kept); to every recipient's certificate.
    Smime { own: Vec<u8>, to: Vec<Vec<u8>> },
}

/// How an incoming message is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayMode {
    /// The plain-text part, or a text conversion of the HTML.
    #[default]
    Plain,
    /// A cleaned-up subset of the HTML: text structure, links and the message's own
    /// pictures, no styles or remote content.
    Simplified,
    /// The HTML as designed, drawn by a layout engine; nothing is loaded from a server.
    Original,
}

/// How close together the rows of the sidebars (folders, address books, calendars) sit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Density {
    Compact,
    #[default]
    Normal,
    Comfortable,
}

/// What a folder's list is ordered by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortBy {
    #[default]
    Date,
    From,
    Subject,
}

/// How a folder's list is ordered; newest first unless the user chose otherwise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Sort {
    pub by: SortBy,
    #[serde(default)]
    pub ascending: bool,
}

/// The message list as cards (sender, subject and a line of the text) or as a table of columns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ListLayout {
    #[default]
    Cards,
    Table,
}

/// The widths of the table's From and Date columns, in points; Subject takes the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Columns {
    pub from: u16,
    pub date: u16,
}

impl Default for Columns {
    fn default() -> Self {
        Self { from: 200, date: 130 }
    }
}

/// User preferences, stored apart from the accounts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// How messages are shown unless a sender has its own setting.
    #[serde(default)]
    pub display: DisplayMode,
    /// Per-sender overrides, by lower-case address.
    #[serde(default)]
    pub sender_display: std::collections::BTreeMap<String, DisplayMode>,
    /// Write messages in Markdown and send them as plain text plus HTML.
    #[serde(default = "yes")]
    pub rich_outgoing: bool,
    /// Senders (lower-case addresses) whose messages may load remote images and styles in the original view.
    #[serde(default)]
    pub remote_senders: std::collections::BTreeSet<String>,
    /// Seconds a message waits after Send, so it can be taken back; 0 sends at once.
    #[serde(default = "undo_secs")]
    pub undo_send_secs: u32,
    /// Hold suspicious mail from new senders apart from the Inbox.
    #[serde(default = "yes")]
    pub hold_suspicious: bool,
    /// Senders the user marked: a lower-case address, or `@domain` for a whole organisation; `true` not
    /// spam, `false` spam.
    /// shortcut: the marks stay on this computer; the messages marked move to and from the server's Spam
    /// folder, but a new message from a marked sender is only held here. A Sieve rule (or the server's
    /// own filter learning from the Spam folder) would hold it on every device.
    #[serde(default)]
    pub marked: std::collections::BTreeMap<String, bool>,
    /// Show a conversation as one row in the list, its messages together in the reader.
    #[serde(default = "yes")]
    pub threads: bool,
    /// The message shows beside the list; off, it opens in a tab.
    #[serde(default = "yes")]
    pub reading_pane: bool,
    /// With the reading pane, it is under the list instead of beside it.
    #[serde(default)]
    pub reader_below: bool,
    /// Cards or a table.
    #[serde(default)]
    pub list_layout: ListLayout,
    #[serde(default)]
    pub columns: Columns,
    /// The order chosen for a folder's list, by [`Settings::sort_key`]; newest first when not here.
    #[serde(default)]
    pub sorts: std::collections::BTreeMap<String, Sort>,
    /// Accounts (by [`Account::key`]) folded in the sidebar, so they stay folded at the next start, and
    /// the folders opened (folders start folded).
    #[serde(default)]
    pub folded: std::collections::BTreeSet<String>,
    /// How close together the sidebars' rows sit.
    #[serde(default)]
    pub density: Density,
    /// Timings and errors written to a log file, to send when something is slow or fails.
    #[serde(default)]
    pub diagnostics: bool,
    /// Link parameters removed before a link is opened or copied, besides the known tracking ones:
    /// names separated by spaces or commas; one ending in `*` removes every parameter starting so.
    #[serde(default)]
    pub link_params: String,
    /// The address books synced over CardDAV; their passwords are in the credential store.
    #[serde(default)]
    pub address_books: Vec<AddressBook>,
    /// The calendars, synced over CalDAV or on this computer; passwords in the credential store.
    #[serde(default)]
    pub calendars: Vec<CalendarSource>,
    /// Mark the words spelled wrong in the message being written.
    #[serde(default = "yes")]
    pub spelling: bool,
    /// The dictionary new messages are checked with, by code ("it_IT"); empty: the system's language.
    #[serde(default)]
    pub spelling_language: String,
    /// Words the user added, never marked wrong.
    #[serde(default)]
    pub spelling_words: std::collections::BTreeSet<String>,
    /// Send asks first when words are marked wrong.
    #[serde(default)]
    pub spelling_before_send: bool,
    /// Where the archive, message files and keys are kept; empty for the system's data folder.
    #[serde(default)]
    pub data_folder: String,
    /// A folder the data is to be moved to at the next start; empty when none.
    #[serde(default)]
    pub moving_to: String,
    /// The rules applied to new mail in each account's Inbox, in order.
    #[serde(default)]
    pub filters: Vec<Filter>,
    /// By account key, the highest Inbox UID the filters have seen: mail above it is new to them.
    #[serde(default)]
    pub filtered_upto: std::collections::BTreeMap<String, u32>,
    /// Labels named and coloured here: the five standard ones renamed or recoloured, and the user's
    /// own, in the order shown. The server keeps only their keywords.
    #[serde(default)]
    pub labels: Vec<Label>,
    /// Searches kept by name in the sidebar, in the order shown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub saved_searches: Vec<SavedSearch>,
    /// The tabs open when the app was last closed, in order, opened again at the next start.
    #[serde(default)]
    pub open_tabs: Vec<OpenTab>,
    /// Which of `open_tabs` was shown; none for the mail.
    #[serde(default)]
    pub shown_tab: Option<usize>,
    /// The language model that drafts replies and summarises conversations; off when it has no provider.
    #[serde(default)]
    pub assistant: Assistant,
    /// Reminders of events and tasks that went off and are not dismissed yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reminders: Vec<Reminder>,
    /// Up to when (Unix seconds) reminders were looked for: the next look starts there, so one that
    /// went off while the app was closed still shows. 0 before the first look.
    #[serde(default)]
    pub reminders_checked: i64,
    /// The reminder a new event starts with, in seconds from its start (before when negative): one at a
    /// time, and one all day (from its midnight). None for no reminder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reminder_timed: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reminder_all_day: Option<i64>,
}

/// A reminder that went off, as kept until it is dismissed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reminder {
    /// The `UID` of its event or task.
    pub uid: String,
    pub task: bool,
    pub title: String,
    /// The occurrence it is for (an event's start, a task's due time), Unix seconds.
    pub start: i64,
    pub all_day: bool,
    /// When it went off.
    pub at: i64,
    /// Put off until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozed: Option<i64>,
}

/// A tab kept from one run to the next.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenTab {
    /// A part of the app, by its name ("calendar").
    Section(String),
    /// A message of the archive, or its source.
    Message { id: u64, source: bool },
}

/// Where the assistant's requests go; the key is in the credential store, never here.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assistant {
    #[serde(default)]
    pub provider: Option<LlmProvider>,
    /// The model's id, as the provider's list gave it.
    #[serde(default)]
    pub model: String,
    /// The server's address, up to `/v1` ("http://localhost:11434/v1"); empty for the provider's own.
    #[serde(default)]
    pub url: String,
    /// Send without asking each time; asked again when the provider changes.
    #[serde(default)]
    pub trusted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LlmProvider {
    Anthropic,
    OpenAi,
    /// A server on this computer or network speaking OpenAI's API (Ollama, LM Studio, llama.cpp).
    Local,
}

impl LlmProvider {
    pub const ALL: [Self; 3] = [Self::Anthropic, Self::OpenAi, Self::Local];

    pub fn name(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic (Claude)",
            Self::OpenAi => "OpenAI",
            Self::Local => "Local server",
        }
    }

    /// The credential store's name for its key.
    pub fn key(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Local => "local",
        }
    }
}

/// A search kept by name: opening it runs the query again, so it shows the mail of now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSearch {
    pub name: String,
    /// As typed in the search box, operators included ("from:ada in:inbox is:unread").
    pub query: String,
}

/// A label as this computer shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Label {
    /// The IMAP keyword on the messages: `$label1` to `$label5`, or one made from the name.
    pub keyword: String,
    pub name: String,
    /// `#RRGGBB`.
    pub color: String,
}

/// A rule for new mail in an account's Inbox: when its conditions hold, its actions are taken.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    /// The account's key (see [`Account::key`]).
    pub account: String,
    pub name: String,
    pub enabled: bool,
    /// Every condition must hold (`true`), or any one of them.
    pub all: bool,
    pub conditions: Vec<Condition>,
    pub actions: Vec<FilterAction>,
    /// The filters after this one are not tried on a message it matched.
    pub stop: bool,
}

/// What a filter looks for; texts match ignoring case, anywhere in the field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Condition {
    /// The sender's name or address.
    From(String),
    /// An address in To or Cc.
    To(String),
    Subject(String),
    Attachment,
}

/// What a filter does to a message it matched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FilterAction {
    /// To another folder of the account, by its name on the server.
    Move(String),
    Read,
    Star,
    /// One of the standard labels, `$label1` to `$label5`: filters saved before [`Self::Keyword`].
    Label(u8),
    /// Any label, by its keyword.
    Keyword(String),
    Trash,
}

fn yes() -> bool {
    true
}

fn quota_warning() -> u8 {
    90
}

fn undo_secs() -> u32 {
    10
}

impl Default for Settings {
    fn default() -> Self {
        Self { display: DisplayMode::default(), sender_display: Default::default(), rich_outgoing: true, undo_send_secs: undo_secs(), remote_senders: Default::default(), hold_suspicious: true, marked: Default::default(), threads: true, reading_pane: true, reader_below: false, list_layout: ListLayout::default(), columns: Columns::default(), sorts: Default::default(), folded: Default::default(), density: Density::default(), diagnostics: false, link_params: String::new(), address_books: Vec::new(), calendars: Vec::new(), spelling: true, spelling_language: String::new(), spelling_words: Default::default(), spelling_before_send: false, data_folder: String::new(), moving_to: String::new(), filters: Vec::new(), filtered_upto: Default::default(), labels: Vec::new(), saved_searches: Vec::new(), open_tabs: Vec::new(), shown_tab: None, assistant: Assistant::default(), reminders: Vec::new(), reminders_checked: 0, reminder_timed: None, reminder_all_day: None }
    }
}

impl Settings {
    /// Where the order of folder `folder` of account `account` is kept in [`Settings::sorts`].
    pub fn sort_key(account: &str, folder: &str) -> String {
        format!("{account}:{folder}")
    }

    pub fn sort_of(&self, key: &str) -> Sort {
        self.sorts.get(key).copied().unwrap_or_default()
    }

    /// The display mode for a message from `address`.
    pub fn mode_for(&self, address: &str) -> DisplayMode {
        self.sender_display.get(&address.trim().to_lowercase()).copied().unwrap_or(self.display)
    }

    pub fn allows_remote(&self, address: &str) -> bool {
        self.remote_senders.contains(&address.trim().to_lowercase())
    }

    /// Remembers that messages from `address` may (or may not any more) load remote content.
    pub fn set_remote(&mut self, address: &str, allow: bool) {
        let key = address.trim().to_lowercase();
        if key.is_empty() {
            return;
        }
        if allow {
            self.remote_senders.insert(key);
        } else {
            self.remote_senders.remove(&key);
        }
    }

    /// How the user marked `address` (or `@domain`): `Some(true)` not spam, `Some(false)` spam.
    pub fn mark_of(&self, address: &str) -> Option<bool> {
        self.marked.get(&address.trim().to_lowercase()).copied()
    }

    /// Marks `address` (or `@domain`) as not spam (`Some(true)`), spam (`Some(false)`), or forgets the mark.
    pub fn set_mark(&mut self, address: &str, not_spam: Option<bool>) {
        let key = address.trim().to_lowercase();
        match not_spam {
            _ if key.is_empty() => {}
            Some(not_spam) => {
                self.marked.insert(key, not_spam);
            }
            None => {
                self.marked.remove(&key);
            }
        }
    }

    /// Remembers `mode` for `address`; a mode equal to the default clears the override.
    pub fn set_sender_mode(&mut self, address: &str, mode: DisplayMode) {
        let key = address.trim().to_lowercase();
        if key.is_empty() {
            return;
        }
        if mode == self.display {
            self.sender_display.remove(&key);
        } else {
            self.sender_display.insert(key, mode);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styled_letters_are_written_plainly_and_the_rest_left_alone() {
        assert_eq!(plain_letters("' 𝗔𝗖𝗠𝗘-𝗥𝗢𝗔𝗗𝗦 '"), "' ACME-ROADS '");
        assert_eq!(plain_letters("𝐀𝐳 𝑎 𝓩 𝔷 𝕒 𝚣 𝟎𝟗 𝟿"), "Az a Z z a z 09 9");
        assert_eq!(plain_letters("ＡＣＭＥ ａｃｍｅ ２０２６"), "ACME acme 2026");
        assert!(matches!(plain_letters("Café 🛣\u{fe0f} α"), std::borrow::Cow::Borrowed("Café 🛣\u{fe0f} α")), "nothing to change, nothing copied");
    }

    #[test]
    fn mail_goes_out_under_the_users_name_unless_it_is_only_the_login() {
        let server = Server { host: "imap.x.org".into(), port: 993, tls: Tls::Tls };
        let account = |name: &str| Account { name: name.into(), user: "ada".into(), email: "ada@x.org".into(), imap: server.clone(), smtp: server.clone(), save_sent: true, keep: Keep::default(), signature: String::new(), smtp_user: None, archive: String::new(), archive_by_year: false, quota_warning: 90, aliases: vec![Alias { email: "info@x.org".into(), ..Alias::default() }, Alias { name: "Acme Support".into(), email: "help@x.org".into(), signature: "Acme".into() }], hidden_folders: Vec::new() };
        assert_eq!(account("Ada Lovelace").sender(), "\"Ada Lovelace\" <ada@x.org>");
        assert_eq!(account("Lovelace, Ada").sender(), "\"Lovelace, Ada\" <ada@x.org>", "quoted: the comma is part of the name");
        assert_eq!(account("Ada \"the\" Countess").sender(), "\"Ada the Countess\" <ada@x.org>");
        for none in ["", "  ", "ada@x.org", "ADA"] {
            assert_eq!(account(none).sender(), "ada@x.org", "{none:?}: what older versions filled in, or nothing");
        }
        assert_eq!(account("Ada L").sender_as("INFO@x.org"), "\"Ada L\" <info@x.org>", "an alias, as written in the account");
        assert_eq!(account("Ada L").sender_as("gone@x.org"), "\"Ada L\" <ada@x.org>", "not an alias (any more): the account's own");
        assert_eq!(account("Ada L").sender_as("help@x.org"), "\"Acme Support\" <help@x.org>", "the alias's own name");
        let mut with_signature = account("Ada L");
        with_signature.signature = "Ada".into();
        assert_eq!((with_signature.signature_for("help@x.org"), with_signature.signature_for("info@x.org"), with_signature.signature_for("")), ("Acme", "Ada", "Ada"));
    }

    #[test]
    fn sender_overrides_beat_the_default_and_clear_themselves() {
        let mut settings = Settings::default();
        assert_eq!(settings.mode_for("a@x.org"), DisplayMode::Plain);
        settings.set_sender_mode(" A@X.org ", DisplayMode::Simplified);
        assert_eq!(settings.mode_for("a@x.org"), DisplayMode::Simplified);
        assert_eq!(settings.mode_for("b@x.org"), DisplayMode::Plain);
        settings.set_sender_mode("a@x.org", DisplayMode::Plain);
        assert!(settings.sender_display.is_empty());
        assert!(!settings.allows_remote("a@x.org"));
        settings.set_remote(" A@X.org ", true);
        assert!(settings.allows_remote("a@x.org"));
        settings.set_remote("a@x.org", false);
        assert!(settings.remote_senders.is_empty());
        settings.set_mark(" Spam@X.org", Some(false));
        assert_eq!(settings.mark_of("spam@x.org"), Some(false));
        settings.set_mark("spam@x.org", None);
        assert_eq!(settings.mark_of("spam@x.org"), None);
    }
}
