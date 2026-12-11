// SPDX-License-Identifier: AGPL-3.0-only

//! IMAP backend: implements [`MailSource`] over one account.

pub mod folder_name;

use std::fmt;
use std::sync::Arc;

use async_imap::imap_proto::{AttributeValue, MailboxDatum, Response, Status};
use async_imap::types::{Fetch, Flag, NameAttribute};
use async_imap::{Client, Session};
use beavermail_core::{AuthCheck, AuthResult, Account, Attachment, Embedded, Encryption, Hit, Keep, MailError, MailSource, Mailbox, MessageBody, MessageId, MessageSummary, Progress, Role, Server, SignedWith, SyncReport, Tls};
use beavermail_store::{Flags, Header, Location, Seen, Store};
use beavermail_vault::{Vault, folder_path, message_path};
use futures::TryStreamExt;
use mail_parser::{MessageParser, MimeHeaders};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_rustls::TlsConnector;

/// Messages fetched by the first sync of a folder: the newest, so the list can fill at once.
const FIRST_CHUNK: u32 = 300;
/// How many UIDs of older history one sync call downloads.
const BACKFILL_SPAN: u32 = 1000;
/// Cached messages whose flags and existence are re-checked on every sync.
const RECONCILE_WINDOW: u32 = 1000;
/// Header fields the list and threading need; the rest of the header is not downloaded.
const HEADER_FIELDS: &str = "BODY.PEEK[HEADER.FIELDS (FROM TO CC REPLY-TO SUBJECT DATE MESSAGE-ID IN-REPLY-TO REFERENCES CONTENT-TYPE X-PRIORITY IMPORTANCE AUTHENTICATION-RESULTS X-SPAM-STATUS X-SPAM-FLAG X-SPAM-BAR X-SPAM-SCORE X-SPAM-REPORT)]";

trait Conn: AsyncRead + AsyncWrite + Unpin + Send + fmt::Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + fmt::Debug> Conn for T {}
type Stream = Box<dyn Conn>;

/// A connection whose end, the server closing it, is an error. The library takes it for the end of
/// the answer being read: a FETCH, SEARCH, SELECT or STORE cut short (after a BYE, say) would read as
/// a complete one, and the empty folder a cut SELECT describes would empty the one here.
#[derive(Debug)]
struct Closing<T>(T);

impl<T: AsyncRead + Unpin> AsyncRead for Closing<T> {
    fn poll_read(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        match std::pin::Pin::new(&mut self.0).poll_read(cx, buf) {
            std::task::Poll::Ready(Ok(())) if buf.filled().len() == before && buf.remaining() > 0 => {
                std::task::Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the server closed the connection")))
            }
            other => other,
        }
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Closing<T> {
    fn poll_write(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, data: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.0).poll_write(cx, data)
    }

    fn poll_flush(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

#[derive(Default)]
struct State {
    session: Option<Session<Stream>>,
    /// When the session was last taken; one quiet for longer is checked before it is used again.
    used: Option<std::time::Instant>,
    /// The folder last chosen on the session, kept only where one caller alone chooses folders (the
    /// reader's connection), so choosing it again can be skipped.
    folder: Option<String>,
    /// QRESYNC is on for the session: a fetch of what changed also names the messages expunged.
    qresync: bool,
    /// The server answers GETQUOTAROOT (RFC 9208).
    quota: bool,
    /// The server answers LIST (SUBSCRIBED) (RFC 5258, and IMAP4rev2, where LSUB is deprecated).
    list_subscribed: bool,
}

/// What a write does to one message.
#[derive(Clone)]
enum Op {
    Seen(bool),
    /// The [`PINNED`] keyword.
    Pinned(bool),
    /// `\Flagged`: the star every client shows.
    Starred(bool),
    /// A label, as a keyword: the standard `$label1`… or one of the user's own.
    Label(String, bool),
    Archive,
    Trash,
    /// To the folder with this role (Spam, or back to the Inbox).
    Move(Role),
    /// To the account's folder of this name.
    Folder(String),
    /// Permanent delete; allowed only inside the trash folder.
    Erase,
    /// Permanent delete from any folder: when the mailbox is full and Trash takes nothing more.
    Purge,
}

pub struct ImapSource {
    config: Config,
    /// How often a server without IDLE is asked whether anything changed.
    poll_interval: std::time::Duration,
    /// Identity of the account in the archive.
    account: String,
    /// The address mail comes to, whose own key opens what is encrypted to it.
    address: String,
    store: Arc<Store>,
    /// Where the downloaded messages live, encrypted.
    files: Arc<Vault>,
    state: Mutex<State>,
    /// A connection of its own for the messages the user opens, so they never wait behind the
    /// background work on `state`.
    reader: Mutex<State>,
    /// Folders where the server describes a message's structure in a way that cannot be read: their
    /// headers are fetched without it, so that one message does not stop the whole folder.
    plain: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Where Archive moves messages: the account's choice of folder (empty for the server's archive)
    /// and whether into a folder for each year. Changed with the account's settings, see [`Self::set_archive`].
    archive: std::sync::Mutex<(String, bool)>,
    /// [`Account::hidden_folders`], changed with the account's settings, see [`Self::set_hidden`].
    hidden: std::sync::Mutex<Vec<String>>,
    /// Every folder the server listed last, hidden ones included, as (name, role, separator).
    listed: std::sync::Mutex<Vec<(String, Role, Option<char>)>>,
    /// The server listed no subscribed folder last time: it keeps none, or none were ever made.
    no_subscriptions: std::sync::atomic::AtomicBool,
    /// What [`Self::auth_server`] found, and whether it was learned (then it is final) and when not.
    auth_server: std::sync::Mutex<Option<(String, Option<std::time::Instant>)>>,
    /// Messages as (folder, uid) whose flags were changed here and are on their way to the server: a
    /// sync meanwhile leaves them as they are.
    writing: std::sync::Mutex<std::collections::HashSet<(String, u32)>>,
    /// Folders whose flags were all read again in this run (see [`Self::sync_with`]).
    checked: std::sync::Mutex<std::collections::HashSet<String>>,
}

/// What a connection needs: the account's IMAP server and its credentials.
struct Config {
    server: Server,
    user: String,
    password: String,
    /// The user chose to work offline: no connection is opened, and an open one is dropped.
    offline: std::sync::atomic::AtomicBool,
    /// The server has UIDPLUS, as the last connection said: one message alone can be expunged.
    uidplus: std::sync::atomic::AtomicBool,
    /// The folders on this computer: there is no server, the archive is all there is.
    local: bool,
}

impl ImapSource {
    /// Working offline: every call that needs the server answers [`MailError::Offline`] at once, and
    /// the archive keeps answering the rest.
    pub fn set_offline(&self, offline: bool) {
        self.config.offline.store(offline, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether a message can be deleted for good outside Trash ([`Self::purge`]): the server has UIDPLUS.
    pub fn purges(&self) -> bool {
        self.config.uidplus.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Deletes a message for good wherever it is, without a copy in Trash: what is left when the
    /// mailbox is full and Trash refuses it.
    pub async fn purge(&self, id: MessageId) -> Result<(), MailError> {
        self.write(id, Op::Purge).await
    }

    /// Puts a whole message into `folder` with its flags: one moved here from another account or from
    /// this computer. On a server it is listed at the folder's next sync.
    pub async fn add(&self, folder: &str, raw: &[u8], flags: &Flags) -> Result<(), MailError> {
        if self.config.local {
            return self.keep(folder, raw, flags).map(drop);
        }
        let mut marks: Vec<&str> = flags.labels.split_whitespace().collect();
        marks.extend([(!flags.unread, "\\Seen"), (flags.starred, "\\Flagged"), (flags.pinned, PINNED)].into_iter().filter_map(|(on, f)| on.then_some(f)));
        let mut state = self.state.lock().await;
        let session = state.session(&self.config).await?;
        let added = session.append(folder, Some(&format!("({})", marks.join(" "))), None, raw).await;
        added.map_err(|e| state.failed(e))
    }

    /// The message as stored on this computer, without going to the server; `None` when it is not stored.
    pub fn stored_body(&self, id: MessageId) -> Result<Option<MessageBody>, MailError> {
        let at = self.store.locate(id)?.ok_or(MailError::NotFound)?;
        let path = self.file_of(&at.account, &at.folder, at.uid)?;
        self.files.read(&path)?.map(|raw| parse_body(&raw)).transpose()
    }

    /// The message as the server holds it, every header and part: from this computer when stored, else
    /// downloaded and kept.
    pub async fn source(&self, id: MessageId) -> Result<Vec<u8>, MailError> {
        let at = self.store.locate(id)?.ok_or(MailError::NotFound)?;
        let path = self.file_of(&at.account, &at.folder, at.uid)?;
        if let Some(raw) = self.files.read(&path).ok().flatten() {
            return Ok(raw);
        }
        let raw = self.download(&at).await?;
        // As for the body: failing to keep the file does not stop the message from opening.
        if self.files.write(&path, &raw).is_ok() {
            self.store.mark_stored(&at.account, &at.folder, at.uid)?;
        }
        Ok(raw)
    }

    /// The name the account's own server writes its `Authentication-Results` under (the authserv-id),
    /// so its checks can be told from those a sender wrote: learned from the account's mail (see
    /// [`own_auth_server`]), else the IMAP server's name. Asked again every few minutes until learned.
    pub fn auth_server(&self) -> String {
        let mut known = self.auth_server.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((name, asked)) = known.as_ref()
            && asked.is_none_or(|at| at.elapsed() < std::time::Duration::from_secs(600))
        {
            return name.clone();
        }
        let rows = self.store.recent_headers(&self.account, 300).unwrap_or_default();
        let found = match own_auth_server(&rows) {
            Some(name) => (name, None),
            None => (self.config.server.host.clone(), Some(std::time::Instant::now())),
        };
        *known = Some(found.clone());
        found.0
    }

    /// What the kept header fields say (sender, Reply-To, the server's checks), without text or
    /// attachments; `None` when they were not read yet.
    pub fn header_body(&self, id: MessageId) -> Result<Option<MessageBody>, MailError> {
        self.store.headers(id)?.filter(|raw| !raw.is_empty()).map(|raw| parse_body(&raw)).transpose()
    }

    /// Creates the source over the shared archive; the connection is opened on first use.
    pub fn new(account: &Account, password: String, store: Arc<Store>, files: Arc<Vault>) -> Self {
        let config = Config { server: account.imap.clone(), user: account.user.clone(), password, offline: Default::default(), uidplus: Default::default(), local: false };
        Self { config, poll_interval: std::time::Duration::from_secs(180), account: account.key(), address: account.address().to_lowercase(), store, files, state: Mutex::new(State::default()), reader: Mutex::new(State::default()), plain: Default::default(), archive: std::sync::Mutex::new((account.archive.clone(), account.archive_by_year)), hidden: std::sync::Mutex::new(account.hidden_folders.clone()), listed: Default::default(), no_subscriptions: Default::default(), auth_server: std::sync::Mutex::new(None), writing: Default::default(), checked: Default::default() }
    }

    /// The folders on this computer ([`Account::local`]): a source without a server, over the same archive, whose messages
    /// are only those [`Self::keep`] put there. Reading, searching and flags work as for an account;
    /// what needs a server (sync, watch, drafts, Sent) does nothing or says there is none.
    pub fn local(store: Arc<Store>, files: Arc<Vault>) -> Self {
        let mut source = Self::new(&Account::local(), String::new(), store, files);
        source.config.local = true;
        source
    }

    /// Whether this is the folders on this computer ([`Self::local`]).
    pub fn is_local(&self) -> bool {
        self.config.local
    }

    /// Puts message `raw` (RFC 5322 bytes) in `folder` of the folders on this computer, with `flags`:
    /// the file is written and the message listed and made searchable. Only for [`Self::local`].
    pub fn keep(&self, folder: &str, raw: &[u8], flags: &Flags) -> Result<MessageId, MailError> {
        if !self.config.local {
            return Err(backend("only the folders on this computer take messages this way"));
        }
        if !self.store.folders(&self.account)?.iter().any(|f| f.name == folder) {
            return Err(backend(format!("there is no folder {folder} any more")));
        }
        let uid = self.store.uid_range(&self.account, folder)?.map_or(1, |(_, highest, _)| highest + 1);
        let mut header = local_header(uid, raw).ok_or_else(|| backend("this is not a message"))?;
        (header.unread, header.pinned, header.starred, header.labels) = (flags.unread, flags.pinned, flags.starred, flags.labels.clone());
        self.files.write(&self.file_of(&self.account, folder, uid)?, raw)?;
        self.store.add_headers(&self.account, folder, &[header])?;
        self.store.mark_stored(&self.account, folder, uid)?;
        let id = self.store.id_of(&self.account, folder, uid)?.ok_or(MailError::NotFound)?;
        if let Ok(body) = self.readable(raw) {
            index(&self.store, id, &Location { account: self.account.clone(), folder: folder.to_owned(), uid }, body.as_ref())?;
        }
        Ok(id)
    }

    /// Removes message `id` from the folders on this computer, its file too.
    /// Makes the Inbox, Archive and Trash on this computer where they are missing: always there, never renamed or deleted.
    fn local_folders(&self) -> Result<(), MailError> {
        let mut all: Vec<(String, Role)> = self.store.folders(&self.account)?.into_iter().map(|f| (f.name, f.role)).collect();
        let before = all.clone();
        for (name, role) in [("Inbox", Role::Inbox), ("Archive", Role::Archive), ("Trash", Role::Trash)] {
            if all.iter().any(|(_, r)| *r == role) {
                continue;
            }
            match all.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
                Some(taken) => taken.1 = role,
                None => all.push((name.to_string(), role)),
            }
        }
        if all != before {
            self.store.set_folders(&self.account, &all)?;
            for (name, _) in all.iter().filter(|f| !before.contains(f)) {
                self.store.set_delimiter(&self.account, name, Some('/'))?;
            }
        }
        Ok(())
    }

    fn forget_local(&self, id: MessageId) -> Result<(), MailError> {
        let at = self.store.locate(id)?.ok_or(MailError::NotFound)?;
        self.drop_files(&at.folder, &[at.uid]);
        self.store.remove(id)
    }

    /// The body of a message as the reader shows it: decrypted with the account's own key when it is
    /// encrypted, with what its signature says, checked against the key its sender was first seen with.
    /// A key the message announces (Autocrypt) is kept when none is yet.
    fn read(&self, raw: &[u8]) -> Result<MessageBody, MailError> {
        let from = beavermail_crypto::sender_of(raw);
        let mut known: Vec<Vec<u8>> = from.as_deref().and_then(|from| self.store.peer_key(from).ok().flatten()).into_iter().collect();
        // The user's own mail is checked with every key they had, not only the first one seen.
        if from.is_some_and(|from| from.eq_ignore_ascii_case(&self.address)) {
            known.extend(self.own_keys().iter().filter_map(|secret| beavermail_crypto::public_key(secret)));
        }
        if known.is_empty()
            && let Some((address, key)) = beavermail_crypto::autocrypt_key(raw)
        {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            let _ = self.store.learn_peer_key(&address, &key, now); // not keeping it only means checking with it again next time
        }
        let (opened, kind) = match beavermail_crypto::decrypt(raw, &self.own_keys(), &known) {
            Some(opened) => (Some(opened), SignedWith::OpenPgp),
            None => (beavermail_crypto::decrypt_smime(raw, &self.own_certificates()), SignedWith::Smime),
        };
        let mut body = match opened {
            None => self.signed(raw, raw, None, &known)?,
            Some(beavermail_crypto::Opened::Message(plain, inside)) => MessageBody { encryption: Some(Encryption::Opened(kind)), ..self.signed(raw, &plain, inside, &known)? },
            Some(beavermail_crypto::Opened::NoKey) => MessageBody { encryption: Some(Encryption::NoKey(kind)), ..parse_body(raw)? },
            Some(beavermail_crypto::Opened::Failed(why)) => MessageBody { encryption: Some(Encryption::Failed(kind, why)), ..parse_body(raw)? },
        };
        if matches!(body.encryption, Some(Encryption::NoKey(_) | Encryption::Failed(..))) {
            body.attachments.clear(); // only the sealed data, of no use to open
            body.embedded.clear();
        }
        Ok(body)
    }

    /// The body of `message` (the decrypted form of `raw`, or `raw` itself) with what its signature says:
    /// `inside`, a signature the decryption already checked, or one in the message, which may wrap its
    /// content (S/MIME in one piece). The certificate of a valid S/MIME signature is kept, to encrypt to
    /// its owner later.
    fn signed(&self, raw: &[u8], message: &[u8], inside: Option<beavermail_core::Signature>, known: &[Vec<u8>]) -> Result<MessageBody, MailError> {
        let roots = beavermail_crypto::system_roots();
        let (shown, signature) = match inside {
            Some(signature) => (message.to_vec(), Some(signature)),
            None => match beavermail_crypto::unwrap_signed(message, roots) {
                Some((content, signature)) => (content, Some(signature)),
                None => (message.to_vec(), beavermail_crypto::verify(message, known, roots)),
            },
        };
        if let Some(beavermail_core::Signature { kind: SignedWith::Smime, check: beavermail_core::SignatureCheck::Valid { signer, .. } }) = &signature
            && let Some(cert) = beavermail_crypto::signer_certificate(message).or_else(|| beavermail_crypto::signer_certificate(raw))
        {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            let _ = self.store.learn_peer_cert(signer, &cert, now);
        }
        Ok(MessageBody { signature, ..parse_body(&shown)? })
    }

    /// The account's own S/MIME certificates, from the vault: the current one first, then those it replaced.
    fn own_certificates(&self) -> Vec<Vec<u8>> {
        self.own_files(&beavermail_crypto::certificate_path(&self.address))
    }

    /// The account's own OpenPGP keys, from the vault: the current one first, then those it replaced;
    /// none when encryption is not set up (or the vault is locked).
    fn own_keys(&self) -> Vec<Vec<u8>> {
        self.own_files(&beavermail_crypto::key_path(&self.address))
    }

    /// The text and files of a stored message as search and the attachment library see them: decrypted
    /// with the account's own keys (no sender's key is checked or learned, as reading it does), its
    /// content unwrapped when signed in one piece, as [`MailSource::attachment`] finds its files.
    /// `Ok(None)`: encrypted, and no key here opens it.
    fn readable(&self, raw: &[u8]) -> Result<Option<MessageBody>, MailError> {
        let plain = match beavermail_crypto::decrypt(raw, &self.own_keys(), &[]).or_else(|| beavermail_crypto::decrypt_smime(raw, &self.own_certificates())) {
            Some(beavermail_crypto::Opened::Message(plain, _)) => plain,
            Some(_) => return Ok(None),
            None => raw.to_vec(),
        };
        let content = beavermail_crypto::unwrap_signed(&plain, &[]).map_or(plain, |(content, _)| content);
        parse_body(&content).map(Some)
    }

    /// The file at `current` and the ones it replaced.
    fn own_files(&self, current: &std::path::Path) -> Vec<Vec<u8>> {
        let retired = self.files.list(&beavermail_crypto::retired_dir(current)).unwrap_or_default();
        std::iter::once(current.to_path_buf()).chain(retired).filter_map(|path| self.files.read(&path).ok().flatten()).collect()
    }

    /// Signs in and out on a connection of its own, touching nothing: whether the server, its TLS and
    /// the login work.
    pub async fn check(&self) -> Result<(), MailError> {
        let mut session = connect_in_time(&self.config).await?;
        let _ = session.logout().await;
        Ok(())
    }

    pub fn with_poll_interval(mut self, interval: std::time::Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Path of a message's file in the vault.
    fn file_of(&self, account: &str, folder: &str, uid: u32) -> Result<std::path::PathBuf, MailError> {
        let validity = self.store.folder_state(account, folder)?.uidvalidity.unwrap_or(0);
        Ok(message_path(account, folder, validity, uid))
    }

    /// Deletes the files of messages that no longer exist on the server.
    /// The server's separator between a folder and those inside it, from an empty LIST (RFC 9051 6.3.9).
    async fn delimiter(&self, state: &mut State) -> Result<Option<char>, MailError> {
        if self.config.local {
            return Ok(Some('/'));
        }
        let listed = answered(state.session(&self.config).await?, "LIST \"\" \"\"", |r| match r {
            Response::MailboxData(MailboxDatum::List(list)) => list.delimiter.as_deref().and_then(|d| d.chars().next()),
            _ => None,
        })
        .await;
        match listed {
            Ok(found) => Ok(found.into_iter().next()),
            Err(e) => Err(state.failed(e)),
        }
    }

    /// Renames folder `from` to `to` on the server, then here: the folders inside it and their messages
    /// follow, keeping their ids, flags and files. `to` is checked already.
    async fn move_folder(&self, mut state: tokio::sync::MutexGuard<'_, State>, from: &str, to: &str, delimiter: Option<char>) -> Result<String, MailError> {
        if !self.config.local {
            let renamed = state.session(&self.config).await?.rename(from, to).await;
            if let Err(e) = renamed {
                return Err(state.failed(e));
            }
            let _ = state.session(&self.config).await?.subscribe(to).await;
        }
        drop(state);
        // Without a separator the server keeps no folders inside others, so any will do.
        for (old, new) in self.store.rename_folder(&self.account, from, to, delimiter.unwrap_or('/'))? {
            self.move_files(&old, &new);
        }
        Ok(to.to_owned())
    }

    /// Moves a renamed folder's stored messages to its new name. They are encrypted for their place, so
    /// each is written again there; one that cannot be (the vault locked) is downloaded again when opened.
    fn move_files(&self, old: &str, new: &str) {
        let (from, to) = (folder_path(&self.account, old), folder_path(&self.account, new));
        for path in self.files.list(&from).unwrap_or_default() {
            let (Some(file), Ok(Some(data))) = (path.file_name(), self.files.read(&path)) else { continue };
            if self.files.write(&to.join(file), &data).is_ok() {
                let _ = self.files.remove(&path);
            }
        }
        let _ = self.files.remove_dir(&from);
    }

    fn drop_files(&self, folder: &str, uids: &[u32]) {
        for uid in uids {
            if let Ok(path) = self.file_of(&self.account, folder, *uid) {
                let _ = self.files.remove(&path); // a leftover file is harmless; the next reset removes the folder
            }
        }
    }
}

/// Whether folder `name` is one of `hidden` or inside one, by the server's `separator`.
pub fn hidden_by(name: &str, separator: Option<char>, hidden: &[String]) -> bool {
    hidden.iter().any(|h| name == h || separator.is_some_and(|d| name.strip_prefix(h.as_str()).is_some_and(|rest| rest.starts_with(d))))
}

/// The folders to hide when an account is first listed: those without a role the user is not
/// subscribed to on the server, unless one inside them is (it needs its parent shown), and only the
/// outermost of them. No subscriptions at all (a server that keeps none) hides nothing.
fn unsubscribed(folders: &[(String, Role)], delimiters: &std::collections::HashMap<String, Option<char>>, subscribed: &[String]) -> Vec<String> {
    if subscribed.is_empty() {
        return Vec::new();
    }
    let separator = |name: &str| delimiters.get(name).copied().flatten();
    let off: Vec<String> = folders
        .iter()
        .filter(|(name, role)| *role == Role::Other && !subscribed.contains(name) && !subscribed.iter().any(|s| hidden_by(s, separator(s), std::slice::from_ref(name))))
        .map(|(name, _)| name.clone())
        .collect();
    off.iter().filter(|name| !hidden_by(name, separator(name), &off.iter().filter(|o| o != name).cloned().collect::<Vec<_>>())).cloned().collect()
}

/// Why the Inbox and the folders with a role keep their names: the app finds some of them by name.
const KEEPS_NAME: &str = "the Inbox and the folders for sent mail, drafts, the archive, spam and the trash keep their names";

/// A folder name the user typed, against what RFC 9051 (5.1) forbids or advises against, and the
/// server's separator, which cannot be inside one level's name.
/// The draft id in a header block fetched for `X-BeaverMail-Draft`.
fn draft_id(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let line = text.lines().find(|l| l.get(..19).is_some_and(|h| h.eq_ignore_ascii_case("x-beavermail-draft:")))?;
    Some(line[19..].trim().to_owned()).filter(|id| !id.is_empty())
}

fn check_name(name: &str, delimiter: Option<char>) -> Result<(), MailError> {
    let refused = match name {
        "" => "the folder needs a name".to_owned(),
        _ if name.chars().any(char::is_control) => "a folder name cannot hold control characters".to_owned(),
        _ if name.contains(['%', '*']) => "a folder name cannot hold % or *: servers read them as wildcards".to_owned(),
        _ if name.starts_with('#') => "a folder name cannot start with #: servers use it for shared folders".to_owned(),
        _ => match delimiter.filter(|d| name.contains(*d)) {
            Some(d) => format!("a folder name cannot contain \"{d}\" on this server: it separates a folder from those inside it"),
            None => return Ok(()),
        },
    };
    Err(backend(refused))
}

fn backend(e: impl fmt::Display) -> MailError {
    MailError::Backend(e.to_string())
}

/// An IMAP error as the app tells it: a connection that ended (the server restarting, the network
/// gone) is being offline for a while, to be tried again, not a failure.
/// The server refused because the folder is missing, and would take it once made (`NO [TRYCREATE]`,
/// RFC 9051 7.1): a CREATE and the command again.
fn try_create(e: &async_imap::error::Error) -> bool {
    matches!(e, async_imap::error::Error::No(why) if why.contains("TryCreate"))
}

/// APPENDs `raw` to `folder`, making the folder first if the server says it is missing.
async fn append_creating(session: &mut Session<Stream>, folder: &str, flags: &str, raw: &[u8]) -> Result<(), async_imap::error::Error> {
    match session.append(folder, Some(flags), None, raw).await {
        Err(e) if try_create(&e) => {
            let _ = session.create(folder).await; // one made meanwhile is as good
            let _ = session.subscribe(folder).await; // shown, as the folders listed are the subscribed ones
            session.append(folder, Some(flags), None, raw).await
        }
        done => done,
    }
}

/// The UID of the message whose answer the library could not parse (a server's malformed description
/// of it), or `None` for any other error. Only the UID: the answer also holds the message's headers.
fn unreadable(e: &async_imap::error::Error) -> Option<String> {
    let async_imap::error::Error::Io(io) = e else { return None };
    let text = io.to_string();
    let (_, answer) = text.split_once("during parsing of")?;
    let (_, after) = answer.split_once("UID ")?;
    Some(after.chars().take_while(char::is_ascii_digit).collect())
}

fn imap_error(e: async_imap::error::Error) -> MailError {
    match e {
        async_imap::error::Error::ConnectionLost | async_imap::error::Error::Io(_) => MailError::Offline(e.to_string()),
        // The library does not know the code, so it stays in the text.
        async_imap::error::Error::No(why) if why.to_ascii_uppercase().contains("[OVERQUOTA]") => MailError::Full(server_text(&why)),
        e => backend(e),
    }
}

/// What the server said after the response code, out of the library's description of the answer.
fn server_text(why: &str) -> String {
    let after = why.split_once(']').map_or(why, |(_, rest)| rest);
    after.trim().trim_end_matches(['"', ')', '}', ' ']).trim().to_owned()
}

/// The account's quota as GETQUOTAROOT tells it for `folder`; `None` without limits.
async fn quota_of(session: &mut Session<Stream>, folder: &str) -> Result<Option<beavermail_core::Quota>, async_imap::error::Error> {
    use async_imap::types::QuotaResourceName;
    let (_, quotas) = session.get_quota_root(folder).await?;
    let mut quota = beavermail_core::Quota::default();
    for resource in quotas.iter().flat_map(|q| &q.resources) {
        let slot = match resource.name {
            QuotaResourceName::Storage => &mut quota.storage,
            QuotaResourceName::Message => &mut quota.messages,
            QuotaResourceName::Atom(_) => continue,
        };
        // Several roots over the Inbox: the tightest limit is the one that refuses first.
        let fuller = |(u, l): (u64, u64)| u.saturating_mul(1000).checked_div(l).unwrap_or(0);
        if resource.limit > 0 && slot.is_none_or(|old| fuller((resource.usage, resource.limit)) > fuller(old)) {
            *slot = Some((resource.usage, resource.limit));
        }
    }
    Ok((quota != beavermail_core::Quota::default()).then_some(quota))
}

/// Runs `command` and keeps what `take` finds in its answer, only once the command's tagged OK came.
/// The library's streams just end when the connection closes (after a BYE, say): an answer cut short
/// would read as a complete one, and what it misses would be forgotten here as gone from the server.
async fn answered<T>(session: &mut Session<Stream>, command: &str, mut take: impl FnMut(&Response<'_>) -> Option<T>) -> Result<Vec<T>, async_imap::error::Error> {
    let tag = session.run_command(command).await?;
    let mut found = Vec::new();
    loop {
        let Some(response) = session.read_response().await? else { return Err(async_imap::error::Error::ConnectionLost) };
        match response.parsed() {
            Response::Done { tag: done, status, outcome } if *done == tag => {
                let why = || outcome.information.as_deref().unwrap_or_default().to_owned();
                return match status {
                    Status::Ok => Ok(found),
                    Status::No => Err(async_imap::error::Error::No(why())),
                    _ => Err(async_imap::error::Error::Bad(why())),
                };
            }
            parsed => found.extend(take(parsed)),
        }
    }
}

/// Runs `command`, one that changes messages, and succeeds only once its tagged OK came: the
/// library's own calls take a connection closed meanwhile (see [`answered`]) for a change made.
async fn done(session: &mut Session<Stream>, command: &str) -> Result<(), async_imap::error::Error> {
    answered(session, command, |_| None::<()>).await.map(|_| ())
}

async fn tls(tcp: TcpStream, host: &str) -> Result<Stream, MailError> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(backend)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from(host.to_owned()).map_err(backend)?;
    let stream = TlsConnector::from(Arc::new(config)).connect(name, tcp).await.map_err(backend)?;
    Ok(Box::new(Closing(stream)))
}

/// How long a server may take to accept the connection.
const CONNECT_WAIT: std::time::Duration = std::time::Duration::from_secs(20);
/// How long a session may stay unused before it is checked with a NOOP.
const QUIET_CHECK: std::time::Duration = std::time::Duration::from_secs(60);

/// A connection that could not be made, said so the user knows what to check. Still offline: a
/// server that is down refuses too, and changes made meanwhile wait for it.
fn unreachable(host: &str, port: u16, e: &std::io::Error) -> MailError {
    match e.kind() {
        std::io::ErrorKind::ConnectionRefused => MailError::Offline(format!("{host} refused the connection on port {port}: check the port, or the server is down")),
        // The lookup's own error has no kind of its own: its text says so on Linux and macOS, its code on
        // Windows (WSAHOST_NOT_FOUND, WSATRY_AGAIN, WSANO_DATA).
        _ if e.to_string().contains("lookup") || matches!(e.raw_os_error(), Some(11001 | 11002 | 11004)) =>MailError::Offline(format!("{host} could not be found: check the server name, or the connection")),
        _ => MailError::Offline(format!("{host} could not be reached: {e}")),
    }
}

/// [`connect`], given up after a while: a server that accepts the connection and then stalls (in TLS,
/// its greeting or the login) would otherwise hold the account's session, and every call waiting on
/// it, for ever.
async fn connect_in_time(c: &Config) -> Result<Session<Stream>, MailError> {
    tokio::time::timeout(2 * CONNECT_WAIT, connect(c)).await.map_err(|_| MailError::Offline(format!("{} stopped answering", c.server.host)))?
}

async fn connect(c: &Config) -> Result<Session<Stream>, MailError> {
    if c.offline.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(MailError::Offline("working offline".into()));
    }
    let Server { host, port, tls: mode } = &c.server;
    let tcp = match tokio::time::timeout(CONNECT_WAIT, TcpStream::connect((host.as_str(), *port))).await {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(e)) => return Err(unreachable(host, *port, &e)),
        Err(_) => return Err(MailError::Offline(format!("{host} did not answer on port {port}"))),
    };
    let mut client = match mode {
        Tls::None => Client::new(Box::new(Closing(tcp)) as Stream),
        Tls::Tls => Client::new(tls(tcp, host).await?),
        Tls::StartTls => {
            let mut plain = Client::new(tcp);
            plain.read_response().await.map_err(backend)?; // server greeting
            plain.run_command_and_check_ok("STARTTLS", None).await.map_err(backend)?;
            Client::new(tls(plain.into_inner(), host).await?)
        }
    };
    if *mode != Tls::StartTls {
        // LOGIN skips the greeting, but AUTHENTICATE would take it for the server's challenge and wait.
        let greeting = client.read_response().await.map_err(backend)?;
        // Credentials never go unencrypted to a server that refuses them so (RFC 9051 6.2.3).
        let said = greeting.as_ref().and_then(|g| greeting_says(g.parsed()));
        if *mode == Tls::None && login_disabled(&mut client, said).await? {
            return Err(encryption_required(host));
        }
    }
    client.login(&c.user, &c.password).await.map_err(|(e, _)| match e.to_string() {
        // The server's code for "sign in over an encrypted connection", not a wrong password.
        why if why.contains("PRIVACYREQUIRED") || why.contains("PrivacyRequired") => encryption_required(host),
        why => MailError::Auth(why),
    })
}

fn encryption_required(host: &str) -> MailError {
    MailError::Backend(format!("{host} signs in only over an encrypted connection: choose STARTTLS or SSL/TLS for incoming mail"))
}

fn refuses_plain_login(caps: &[async_imap::imap_proto::Capability<'_>]) -> bool {
    caps.iter().any(|c| matches!(c, async_imap::imap_proto::Capability::Atom(a) if a.eq_ignore_ascii_case("LOGINDISABLED")))
}

/// What a greeting says of LOGINDISABLED, when it lists the server's capabilities.
fn greeting_says(greeting: &Response<'_>) -> Option<bool> {
    match greeting {
        Response::Data { outcome, .. } => match &outcome.code {
            Some(async_imap::imap_proto::ResponseCode::Capabilities(caps)) => Some(refuses_plain_login(caps)),
            _ => None,
        },
        _ => None,
    }
}

/// Whether the server refuses to sign in over this unencrypted connection (LOGINDISABLED): as its
/// greeting `said`, or else asked.
async fn login_disabled(client: &mut Client<Stream>, said: Option<bool>) -> Result<bool, MailError> {
    if let Some(said) = said {
        return Ok(said);
    }
    let (tx, rx) = async_channel::unbounded();
    client.run_command_and_check_ok("CAPABILITY", Some(tx)).await.map_err(backend)?;
    Ok(std::iter::from_fn(|| rx.try_recv().ok()).any(|r| matches!(r, async_imap::types::UnsolicitedResponse::Other(d) if matches!(d.parsed(), Response::Capabilities(caps) if refuses_plain_login(caps)))))
}

impl State {
    /// The open session, connecting first if needed.
    async fn session(&mut self, config: &Config) -> Result<&mut Session<Stream>, MailError> {
        if config.local {
            return Err(backend("the folders on this computer have no server"));
        }
        if config.offline.load(std::sync::atomic::Ordering::Relaxed) {
            self.session = None; // closed, so nothing more goes over it
            return Err(MailError::Offline("working offline".into()));
        }
        // Servers end quiet sessions (a BYE for inactivity): one that does not answer a NOOP is replaced
        // here, instead of failing the call and showing the account offline.
        if let Some(session) = self.session.as_mut().filter(|_| self.used.is_some_and(|t| t.elapsed() > QUIET_CHECK))
            && !matches!(tokio::time::timeout(CONNECT_WAIT, session.noop()).await, Ok(Ok(())))
        {
            self.session = None;
        }
        if self.session.is_none() {
            self.folder = None;
            let mut session = connect_in_time(config).await?;
            // Folders then say their HIGHESTMODSEQ when chosen (RFC 7162), so a sync can tell that
            // nothing changed, or only flags did; with QRESYNC (which takes CONDSTORE in) the server
            // also names the messages expunged since. A server that refuses is synced as before.
            let caps = session.capabilities().await.ok();
            let has = |cap: &str| caps.as_ref().is_some_and(|c| c.has_str(cap));
            self.qresync = has("QRESYNC") && session.run_command_and_check_ok("ENABLE QRESYNC").await.is_ok();
            if !self.qresync && has("CONDSTORE") {
                let _ = session.run_command_and_check_ok("ENABLE CONDSTORE").await;
            }
            self.quota = has("QUOTA");
            self.list_subscribed = has("LIST-EXTENDED") || has("IMAP4rev2");
            config.uidplus.store(has("UIDPLUS"), std::sync::atomic::Ordering::Relaxed);
            self.session = Some(session);
        }
        self.used = Some(std::time::Instant::now());
        Ok(self.session.as_mut().expect("just connected"))
    }

    /// Maps an IMAP error and drops the session, so the next call reconnects.
    fn failed(&mut self, e: async_imap::error::Error) -> MailError {
        self.session = None;
        imap_error(e)
    }
}

/// The role an RFC 6154 special-use attribute announces.
fn role_of(attributes: &[NameAttribute<'_>]) -> Role {
    attributes
        .iter()
        .find_map(|a| match a {
            NameAttribute::Archive => Some(Role::Archive),
            NameAttribute::Drafts => Some(Role::Drafts),
            NameAttribute::Flagged => Some(Role::Starred),
            NameAttribute::Junk => Some(Role::Junk),
            NameAttribute::Sent => Some(Role::Sent),
            NameAttribute::Trash => Some(Role::Trash),
            _ => None,
        })
        .unwrap_or(Role::Other)
}

/// Marks INBOX, then gives a role by its usual name to folders the server did not flag.
// shortcut: servers without RFC 6154 flags are matched by English folder names.
fn resolve_roles(folders: &mut [(String, Role)]) {
    const BY_NAME: [(Role, &[&str]); 5] = [
        (Role::Drafts, &["Drafts"]),
        (Role::Sent, &["Sent", "Sent Items", "Sent Messages"]),
        (Role::Archive, &["Archive", "Archives"]),
        (Role::Junk, &["Junk", "Spam", "Junk Email"]),
        (Role::Trash, &["Trash", "Deleted Items", "Deleted Messages"]),
    ];
    for (name, role) in folders.iter_mut() {
        if name.eq_ignore_ascii_case("INBOX") {
            *role = Role::Inbox;
        }
    }
    for (wanted, names) in BY_NAME {
        if folders.iter().any(|(_, r)| *r == wanted) {
            continue;
        }
        if let Some((_, role)) = folders.iter_mut().find(|(n, r)| *r == Role::Other && names.iter().any(|w| n.eq_ignore_ascii_case(w))) {
            *role = wanted;
        }
    }
}

fn has_param(params: &async_imap::imap_proto::BodyParams<'_>, name: &str) -> bool {
    params.as_ref().is_some_and(|list| list.iter().any(|(key, _)| key.eq_ignore_ascii_case(name)))
}

/// Whether the message structure has a file attached: a part marked as an attachment, or a named
/// one that is not embedded in the text (embedded parts have a Content-ID).
fn carries_file(structure: &async_imap::imap_proto::BodyStructure<'_>) -> bool {
    use async_imap::imap_proto::BodyStructure::{Basic, Message, Multipart, Text};
    match structure {
        Multipart { bodies, .. } => bodies.iter().any(carries_file),
        Basic { common, other, .. } | Text { common, other, .. } | Message { common, other, .. } => {
            let disposition = common.disposition.as_ref();
            let attached = disposition.is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"));
            let named = disposition.is_some_and(|d| has_param(&d.params, "filename")) || has_param(&common.ty.params, "name");
            attached || (named && other.id.is_none())
        }
    }
}

/// The Message-IDs of a header such as `References`, without angle brackets.
fn ids(value: &mail_parser::HeaderValue<'_>) -> Vec<String> {
    match value.as_text_list() {
        Some(list) => list.iter().map(|id| id.to_string()).collect(),
        None => value.as_text().map(|id| vec![id.to_owned()]).unwrap_or_default(),
    }
}

/// A header block as the archive stores it, or `None` when the fetch has no UID or header, or the
/// message is flagged deleted (another client deleted it and has not expunged it yet: it is gone).
fn header(fetch: &Fetch) -> Option<Header> {
    if fetch.flags().any(|f| f == Flag::Deleted) {
        return None;
    }
    let uid = fetch.uid?;
    let raw = fetch.header().or_else(|| fetch.section(&async_imap::imap_proto::SectionPath::Full(async_imap::imap_proto::MessageSection::Header)))?;
    let message = MessageParser::default().parse_headers(raw)?;
    let fields = header_fields(uid, raw, &message);
    Some(Header {
        timestamp: message.date().map(|d| d.to_timestamp()).or_else(|| fetch.internal_date().map(|d| d.timestamp())).unwrap_or(0),
        unread: !fetch.flags().any(|f| f == Flag::Seen),
        pinned: fetch.flags().any(|f| matches!(f, Flag::Custom(k) if k == PINNED)),
        starred: fetch.flags().any(|f| f == Flag::Flagged),
        labels: labels(fetch.flags()),
        size: fetch.size.unwrap_or(0),
        // The server's description of the message is exact; the Content-Type is a guess for servers
        // that do not send it.
        has_attachments: fetch.bodystructure().map_or_else(
            || message.root_part().content_type().is_some_and(|c| c.ctype().eq_ignore_ascii_case("multipart") && c.subtype().is_some_and(|s| s.eq_ignore_ascii_case("mixed"))),
            carries_file,
        ),
        ..fields
    })
}

/// What a message's header fields say, `raw` being the header block `message` was parsed from; the
/// flags, size and attachments are the caller's to fill in.
fn header_fields(uid: u32, raw: &[u8], message: &mail_parser::Message<'_>) -> Header {
    let sender = message.from().and_then(|a| a.first());
    let date = message.date();
    Header {
        uid,
        // Written plainly: what the list shows, searches and the checks on the sender read.
        from_name: beavermail_core::plain_letters(sender.and_then(|a| a.name()).unwrap_or_default()).into_owned(),
        from_addr: sender.and_then(|a| a.address()).unwrap_or_default().to_owned(),
        subject: beavermail_core::plain_letters(message.subject().unwrap_or_default()).into_owned(),
        received: date.map_or_else(String::new, |d| format!("{:04}-{:02}-{:02} {:02}:{:02}", d.year, d.month, d.day, d.hour, d.minute)),
        timestamp: date.map_or(0, |d| d.to_timestamp()),
        priority: priority(message),
        message_id: message.message_id().unwrap_or_default().to_owned(),
        in_reply_to: ids(message.in_reply_to()).join(" "),
        references: ids(message.references()).join(" "),
        recipients: recipients(message),
        raw: raw.to_vec(),
        ..Header::default()
    }
}

/// The header of a whole message `raw` put in the folders on this computer, as UID `uid`; read, with no
/// flags. `None` when it is not a message.
fn local_header(uid: u32, raw: &[u8]) -> Option<Header> {
    let message = MessageParser::default().parse(raw)?;
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").map(|at| at + 4).or_else(|| raw.windows(2).position(|w| w == b"\n\n").map(|at| at + 2)).unwrap_or(raw.len());
    let fields = header_fields(uid, &raw[..end], &message);
    // Without a date it is as new as the moment it was put here.
    let timestamp = if message.date().is_some() { fields.timestamp } else { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64) };
    Some(Header { timestamp, size: u32::try_from(raw.len()).unwrap_or(u32::MAX), has_attachments: message.attachment_count() > 0, ..fields })
}

/// What the sender marked a message as: 1 high, -1 low, 0 neither. `X-Priority` gives 1 (highest) to 5
/// (lowest), `Importance` high or low.
fn priority(message: &mail_parser::Message<'_>) -> i8 {
    let level = message.header_raw("X-Priority").and_then(|v| v.trim().chars().next()?.to_digit(10));
    match (level, message.header_raw("Importance").map(|v| v.trim().to_ascii_lowercase())) {
        (Some(1 | 2), _) => 1,
        (Some(4 | 5), _) => -1,
        (_, Some(i)) if i == "high" => 1,
        (_, Some(i)) if i == "low" => -1,
        _ => 0,
    }
}

/// The labels among a message's keywords, separated by spaces: the standard ones (`$label1` to
/// `$label5`) and the user's own, which carry no `$`. Keywords that only record what a client did
/// (forwarded, a receipt sent, its own spam verdict) and the pin are left out.
fn labels<'a>(flags: impl Iterator<Item = Flag<'a>>) -> String {
    const NOT_LABELS: [&str; 5] = ["junk", "nonjunk", "notjunk", "forwarded", "phishing"];
    flags
        .filter_map(|f| match f {
            Flag::Custom(k) if k.len() == 7 && k.starts_with("$label") && k.ends_with(['1', '2', '3', '4', '5']) => Some(k.into_owned()),
            Flag::Custom(k) if !k.starts_with('$') && !k.starts_with('\\') && !NOT_LABELS.contains(&k.to_ascii_lowercase().as_str()) => Some(k.into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The To and Cc addresses, lower case, separated by spaces.
fn recipients(message: &mail_parser::Message<'_>) -> String {
    [message.to(), message.cc()].into_iter().flatten().flat_map(|h| h.iter()).filter_map(|a| a.address()).map(str::to_lowercase).collect::<Vec<_>>().join(" ")
}

/// "Name <address>" or a bare address for each entry of an address header.
fn addresses(header: Option<&mail_parser::Address<'_>>) -> Vec<String> {
    header
        .into_iter()
        .flat_map(|h| h.iter())
        .filter_map(|a| match (a.name(), a.address()) {
            (name, Some(address)) => Some(beavermail_core::address_text(name.unwrap_or_default(), address)),
            _ => None,
        })
        .collect()
}

impl ImapSource {
    /// The folder with `role`, listing the account's folders first if the archive has none yet.
    async fn folder_with_role(&self, role: Role) -> Result<Option<String>, MailError> {
        if self.store.folders(&self.account)?.is_empty() {
            self.mailboxes().await?;
        }
        self.store.folder_with_role(&self.account, role)
    }

    /// The folder for `role` among those this client writes to (Drafts, Sent, Trash), made with its
    /// usual name where the server has none yet, as on a new account.
    async fn own_folder(&self, role: Role) -> Result<String, MailError> {
        if let Some(folder) = self.folder_with_role(role).await? {
            return Ok(folder);
        }
        let name = match role {
            Role::Drafts => "Drafts",
            Role::Sent => "Sent",
            Role::Trash => "Trash",
            _ => return Err(backend(format!("this account has no {role:?} folder"))),
        };
        {
            let mut state = self.state.lock().await;
            let session = state.session(&self.config).await?;
            match session.create(name).await {
                // "Already there" (made meanwhile, or not listed) is no harm: the listing below tells.
                Ok(()) | Err(async_imap::error::Error::No(_)) => {}
                Err(e) => return Err(state.failed(e)),
            }
            let _ = state.session(&self.config).await?.subscribe(name).await;
        }
        // Listed again, so the new folder is known here with its role (by its usual name).
        self.mailboxes().await?;
        self.store.folder_with_role(&self.account, role)?.ok_or_else(|| backend(format!("this account has no {name} folder, and the server did not make one")))
    }

    /// Archives into `folder` (empty for the server's archive folder), into a folder for each year
    /// inside it when `by_year`; for the account's settings changed while connected.
    pub fn set_archive(&self, folder: &str, by_year: bool) {
        *self.archive.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = (folder.to_owned(), by_year);
    }

    /// The folders not to show nor sync; they go at the next listing of the folders.
    pub fn set_hidden(&self, folders: &[String]) {
        *self.hidden.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = folders.to_vec();
    }

    /// The folders hidden, as the server's subscriptions said last.
    pub fn hidden(&self) -> Vec<String> {
        self.hidden.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// The server listed no subscribed folder last time: saving a choice subscribes every folder shown.
    pub fn no_subscriptions(&self) -> bool {
        self.no_subscriptions.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Subscribes on the server to every folder listed but `hidden` and those inside them, and
    /// unsubscribes from those; the whole state, so a server that kept none follows it too. A folder
    /// with a role stays subscribed. Then the folders are shown as chosen.
    pub async fn set_subscriptions(&self, hidden: &[String]) -> Result<(), MailError> {
        if !self.config.local {
            let listed = self.server_folders();
            let mut state = self.state.lock().await;
            for (name, role, separator) in &listed {
                let session = state.session(&self.config).await?;
                let done = if *role == Role::Other && hidden_by(name, *separator, hidden) { session.unsubscribe(name).await } else { session.subscribe(name).await };
                match done {
                    // Already so, or a folder gone meanwhile: the next listing tells.
                    Ok(()) | Err(async_imap::error::Error::No(_)) => {}
                    Err(e) => return Err(state.failed(e)),
                }
            }
        }
        self.set_hidden(hidden);
        Ok(())
    }

    /// Every folder the server listed last, hidden ones included: (name, role, separator). Empty
    /// until the folders have been asked once.
    pub fn server_folders(&self) -> Vec<(String, Role, Option<char>)> {
        self.listed.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Where Archive moves message `id`: the folder chosen for the account, or the server's archive;
    /// by year, the folder of its year inside that one, made the first time it is needed.
    async fn archive_folder(&self, id: MessageId) -> Result<String, MailError> {
        let (chosen, by_year) = self.archive.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if self.store.folders(&self.account)?.is_empty() {
            self.mailboxes().await?;
        }
        let folders = self.store.folders(&self.account)?;
        let base = if chosen.is_empty() {
            folders.iter().find(|f| f.role == Role::Archive).ok_or_else(|| backend("this account has no archive folder: choose one in its settings"))?
        } else {
            folders.iter().find(|f| f.name == chosen).ok_or_else(|| backend(format!("there is no folder {chosen} any more: choose another in the account's settings")))?
        };
        if !by_year {
            return Ok(base.name.clone());
        }
        let year = self.store.year_of(id)?.to_string();
        let delimiter = match base.delimiter {
            Some(d) => d,
            None => self.delimiter(&mut *self.state.lock().await).await?.ok_or_else(|| backend("this server keeps no folders inside others, so it cannot archive by year"))?,
        };
        let full = format!("{}{delimiter}{year}", base.name);
        if !folders.iter().any(|f| f.name == full) {
            let created = self.create_folder(Some(&base.name), &year).await;
            self.mailboxes().await?; // listed here at once, so the sidebar shows it
            // Made meanwhile by another client is as good as made here.
            if let Err(e) = created
                && !self.store.folders(&self.account)?.iter().any(|f| f.name == full)
            {
                return Err(e);
            }
        }
        Ok(full)
    }

    /// Applies `op` to one message on the server, then mirrors it in the archive.
    async fn write(&self, id: MessageId, op: Op) -> Result<(), MailError> {
        if self.config.local {
            return self.write_local(id, op);
        }
        let at = self.store.locate(id)?.ok_or(MailError::NotFound)?;
        let target = match &op {
            Op::Seen(_) | Op::Pinned(_) | Op::Starred(_) | Op::Label(..) | Op::Erase | Op::Purge => None,
            Op::Archive => Some(self.archive_folder(id).await?),
            Op::Trash => Some(self.own_folder(Role::Trash).await?),
            Op::Move(role) => Some(self.folder_with_role(*role).await?.ok_or_else(|| backend(format!("this account has no {role:?} folder")))?),
            // One removed or renamed meanwhile (on the server, or from another client) is not created again.
            Op::Folder(name) => {
                if self.store.folders(&self.account)?.is_empty() {
                    self.mailboxes().await?;
                }
                Some(self.store.folders(&self.account)?.into_iter().find(|f| f.name == *name).ok_or_else(|| backend(format!("there is no folder {name} any more")))?.name)
            }
        };
        if matches!(op, Op::Erase) && self.folder_with_role(Role::Trash).await?.as_deref() != Some(at.folder.as_str()) {
            return Err(backend("only messages in Trash can be erased"));
        }
        if target.as_deref() == Some(at.folder.as_str()) {
            return Err(backend(format!("the message is already in {}", at.folder)));
        }
        // A flag is set here at once, so a list read meanwhile shows it; undone if the server refuses,
        // kept when it cannot be reached (the change waits to be sent).
        let flag = target.is_none() && !matches!(op, Op::Erase | Op::Purge);
        let key = (at.folder.clone(), at.uid);
        // Kept as waiting for the server first: whatever stops the change on its way (the app closed,
        // the connection lost), the next sync of the folder sends it again.
        let waiting = flag_of(&op);
        if let Some((name, on)) = &waiting {
            self.store.add_pending(&self.account, &at.folder, at.uid, name, *on)?;
        }
        if flag {
            self.set_flag(id, &op, true)?;
            self.writing.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key.clone());
        }
        let result = self.send(&at, &op, target).await;
        if flag {
            self.writing.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key);
            if result.as_ref().is_err_and(|e| !matches!(e, MailError::Offline(_))) {
                let _ = self.set_flag(id, &op, false);
            }
            if let Some((name, on)) = waiting.filter(|_| !matches!(result, Err(MailError::Offline(_)))) {
                self.store.drop_pending(&self.account, &at.folder, at.uid, &name, on)?;
            }
            return result;
        }
        result?;
        self.drop_files(&at.folder, &[at.uid]);
        self.store.remove(id)
    }

    /// [`Self::write`] in the folders on this computer: the archive is all there is to change.
    fn write_local(&self, id: MessageId, op: Op) -> Result<(), MailError> {
        match op {
            Op::Erase | Op::Purge => self.forget_local(id),
            Op::Archive | Op::Trash | Op::Move(_) => {
                let role = match op {
                    Op::Archive => Role::Archive,
                    Op::Trash => Role::Trash,
                    Op::Move(role) => role,
                    _ => unreachable!(),
                };
                self.local_folders()?;
                let name = self.store.folder_with_role(&self.account, role)?.ok_or_else(|| backend("the folders on this computer have no spam folder"))?;
                self.write_local(id, Op::Folder(name))
            }
            Op::Folder(name) => {
                let at = self.store.locate(id)?.ok_or(MailError::NotFound)?;
                if name == at.folder {
                    return Err(backend(format!("the message is already in {}", at.folder)));
                }
                let raw = self.files.read(&self.file_of(&self.account, &at.folder, at.uid)?)?.ok_or(MailError::NotFound)?;
                let flags = self.store.flags_since(&self.account, &at.folder, at.uid)?.into_iter().find(|(uid, _)| *uid == at.uid).map(|(_, f)| f).unwrap_or_default();
                // Put there first: a failure leaves it where it was, never nowhere.
                self.keep(&name, &raw, &flags)?;
                self.forget_local(id)
            }
            flag => self.set_flag(id, &flag, true),
        }
    }

    /// Mirrors a flag change in the archive (`forward`), or undoes it.
    fn set_flag(&self, id: MessageId, op: &Op, forward: bool) -> Result<(), MailError> {
        match op {
            Op::Seen(seen) => self.store.set_unread(id, *seen != forward),
            Op::Pinned(on) => self.store.set_pinned(id, *on == forward),
            Op::Starred(on) => self.store.set_starred(id, *on == forward),
            Op::Label(keyword, on) => self.store.set_label(id, keyword, *on == forward),
            Op::Archive | Op::Trash | Op::Move(_) | Op::Folder(_) | Op::Erase | Op::Purge => Ok(()),
        }
    }

    /// Makes `op` on the server.
    async fn send(&self, at: &Location, op: &Op, target: Option<String>) -> Result<(), MailError> {
        let mut state = self.state.lock().await;
        let session = state.session(&self.config).await?;
        let result = async {
            let selected = session.select(&at.folder).await?;
            let uid = at.uid.to_string();
            if let Some((flag, on)) = flag_of(op) {
                return store_flag(session, &selected.permanent_flags, &uid, &flag, on).await;
            }
            match (op, target) {
                (_, Some(dest)) => {
                    let mut moved = session.uid_mv(&uid, &dest).await;
                    if moved.as_ref().is_err_and(try_create) {
                        let _ = session.create(&dest).await;
                        let _ = session.subscribe(&dest).await;
                        moved = session.uid_mv(&uid, &dest).await;
                    }
                    if moved.is_err() {
                        // Without MOVE: a copy, then the original goes.
                        if let Err(e) = session.uid_copy(&uid, &dest).await {
                            if !try_create(&e) {
                                return Err(e);
                            }
                            let _ = session.create(&dest).await;
                            let _ = session.subscribe(&dest).await;
                            session.uid_copy(&uid, &dest).await?;
                        }
                        done(session, &format!("UID STORE {uid} +FLAGS.SILENT (\\Deleted)")).await?;
                        done(session, &format!("UID EXPUNGE {uid}")).await?;
                    }
                }
                (Op::Erase | Op::Purge, _) => {
                    done(session, &format!("UID STORE {uid} +FLAGS.SILENT (\\Deleted)")).await?;
                    // shortcut: needs UIDPLUS; without it the message stays flagged \\Deleted rather than risk expunging others.
                    done(session, &format!("UID EXPUNGE {uid}")).await?;
                }
                (_, None) => {}
            }
            Ok::<(), async_imap::error::Error>(())
        }
        .await;
        result.map_err(|e| state.failed(e))
    }

    /// `structure`: with the server's description of each message's parts, which tells attachments
    /// exactly; without it they are guessed from the Content-Type.
    async fn fetch_headers(session: &mut Session<Stream>, set: &str, by_uid: bool, structure: bool) -> Result<Vec<Header>, async_imap::error::Error> {
        let query = format!("(UID FLAGS INTERNALDATE RFC822.SIZE {}{HEADER_FIELDS})", if structure { "BODYSTRUCTURE " } else { "" });
        let fetches: Vec<Fetch> = if by_uid {
            session.uid_fetch(set, &query).await?.try_collect().await?
        } else {
            session.fetch(set, &query).await?.try_collect().await?
        };
        Ok(fetches.iter().filter_map(header).collect())
    }

    /// Messages fetched together: enough to keep the connection busy, small enough that opening
    /// a message in the meantime does not wait long.
    const BATCH_MESSAGES: usize = 25;
    const BATCH_BYTES: u64 = 4 * 1024 * 1024;

    /// Makes the text of messages that were stored before searching existed (or whose download did not
    /// get to it) searchable. A message whose file turns out to be missing is marked as not stored, so
    /// the next download fetches it again. Counted in `progress`, paused and stopped with it after any
    /// message: reading one may decrypt it, and the app closing waits for none.
    async fn index_stored(&self, progress: &Progress) -> Result<(), MailError> {
        use std::sync::atomic::Ordering::Relaxed;
        let total = self.store.count_unindexed(&self.account)?;
        if total == 0 {
            return Ok(());
        }
        progress.total.store(total, Relaxed);
        progress.done.store(0, Relaxed);
        progress.set_activity(READING);
        loop {
            let batch = self.store.unindexed(&self.account, 200)?;
            if batch.is_empty() {
                progress.set_activity("");
                return Ok(());
            }
            for (id, folder, uid) in batch {
                while progress.paused.load(Relaxed) && !progress.cancel.load(Relaxed) {
                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                }
                if progress.cancel.load(Relaxed) {
                    return Ok(());
                }
                let path = self.file_of(&self.account, &folder, uid)?;
                match self.files.read(&path) {
                    Ok(Some(raw)) => match self.readable(&raw) {
                        Ok(body) => index(&self.store, id, &Location { account: self.account.clone(), folder, uid }, body.as_ref())?,
                        Err(_) => self.store.mark_indexed(id)?, // not a message: do not look again
                    },
                    Ok(None) => self.store.clear_stored(id)?,
                    Err(MailError::Auth(why)) => return Err(MailError::Auth(why)), // locked: try again after unlocking
                    Err(_) => self.store.mark_indexed(id)?,
                }
                progress.done.fetch_add(1, Relaxed);
                tokio::task::yield_now().await;
            }
        }
    }

    /// The synchronisation itself; see [`MailSource::sync`].
    async fn sync_folder(&self, folder: &str) -> Result<SyncReport, MailError> {
        let mut state = self.state.lock().await;
        loop {
            state.session(&self.config).await?;
            let qresync = state.qresync;
            let session = state.session.as_mut().expect("just connected");
            let result = self.sync_with(session, folder, qresync).await;
            return match result {
                Ok(mut report) if state.quota && folder.eq_ignore_ascii_case("INBOX") => {
                    // Never what fails the sync: a server that refuses tells nothing, one gone fails the next call.
                    match quota_of(state.session.as_mut().expect("just synced"), "INBOX").await {
                        Ok(quota) => report.quota = quota,
                        Err(e) => log::debug!("quota: {e}"),
                    }
                    Ok(report)
                }
                Ok(report) => Ok(report),
                Err(SyncError::Archive(e)) => Err(e),
                // A message the server describes in a way that cannot be read: the folder is read again,
                // on a new connection (the old one is stuck on that answer), without descriptions.
                Err(SyncError::Imap(e)) if self.structured(folder) && let Some(uid) = unreadable(&e) => {
                    // Only the parser's code: the answer it quotes holds the message's headers.
                    let code = e.to_string().split_once("code: ").map(|(_, c)| c.chars().take_while(char::is_ascii_alphanumeric).collect::<String>()).unwrap_or_default();
                    log::warn!("{folder}: the server's description of message {uid} cannot be read ({code}), so this folder is read without them");
                    self.plain.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(folder.to_owned());
                    state.session = None;
                    continue;
                }
                Err(SyncError::Imap(e)) => Err(state.failed(e)),
            };
        }
    }

    /// Whether the headers of `folder` are fetched with each message's structure.
    fn structured(&self, folder: &str) -> bool {
        !self.plain.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(folder)
    }

    /// `qresync`: the session has QRESYNC on (see [`State::qresync`]).
    async fn sync_with(&self, session: &mut Session<Stream>, folder: &str, qresync: bool) -> Result<SyncReport, SyncError> {
        let (account, store) = (self.account.as_str(), &*self.store);
        let structure = self.structured(folder);
        let mut cached = store.folder_state(account, folder)?;
        // Changes made here the server never confirmed go first, so the flags read below include them.
        let pending = store.pending_flags(account, folder)?;
        if !pending.is_empty() {
            let selected = session.select(folder).await?;
            // Another UIDVALIDITY: those UIDs are other messages now, and the reset below forgets them.
            if selected.uid_validity.is_some() && selected.uid_validity == cached.uidvalidity {
                for (uid, flag, on) in &pending {
                    store_flag(session, &selected.permanent_flags, &uid.to_string(), flag, *on).await?;
                    store.drop_pending(account, folder, *uid, flag, *on)?;
                }
            }
        }
        let selected = session.examine(folder).await?;
        let validity = selected.uid_validity.unwrap_or(0);
        if cached.uidvalidity != Some(validity) {
            store.reset_folder(account, folder, validity)?;
            self.files.remove_dir(&folder_path(account, folder))?;
            cached.floor_uid = None;
            cached.seen = None;
        }
        // What the server says of the folder now, against the last complete sync: the same UIDNEXT and
        // count mean no message came or went; the same mod-sequence too, that nothing changed at all.
        let now = selected.highest_modseq.zip(selected.uid_next).map(|(modseq, uid_next)| Seen { modseq, uid_next, exists: selected.exists });
        let same_list = matches!((cached.seen, now), (Some(before), Some(now)) if before.uid_next == now.uid_next && before.exists == now.exists);
        let changed_since = cached.seen.filter(|_| same_list).map(|before| before.modseq);
        let untouched = same_list && cached.seen == now;
        if selected.exists == 0 {
            let all: Vec<u32> = store.flags_since(account, folder, 0)?.into_iter().map(|(u, ..)| u).collect();
            self.drop_files(folder, &all);
            store.remove_uids(account, folder, &all)?;
            return Ok(SyncReport::default());
        }

        // New messages. The first sync takes the newest few by sequence number.
        let range = store.uid_range(account, folder)?;
        let fresh = match range {
            Some(_) if same_list => Vec::new(),
            Some((_, highest, _)) => Self::fetch_headers(session, &format!("{}:*", highest + 1), true, structure).await?.into_iter().filter(|h| h.uid > highest).collect(),
            None => Self::fetch_headers(session, &format!("{}:*", selected.exists.saturating_sub(FIRST_CHUNK - 1).max(1)), false, structure).await?,
        };
        if cached.floor_uid.is_none() {
            let lowest = fresh.iter().map(|h| h.uid).min().or(range.map(|(lo, _, _)| lo));
            // Everything fetched when the folder is small; otherwise history below the lowest UID is missing.
            let floor = if selected.exists <= FIRST_CHUNK { 1 } else { lowest.unwrap_or(1) };
            store.set_floor(account, folder, floor)?;
            cached.floor_uid = Some(floor);
        }
        store.add_headers(account, folder, &fresh)?;

        // Rows from before attachments were tracked: ask the server about a chunk of them.
        for _ in 0..if structure { 20 } else { 0 } {
            let unknown = store.unknown_attachments(account, folder, 300)?;
            if unknown.is_empty() {
                break;
            }
            let set = unknown.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
            let fetches: Vec<Fetch> = session.uid_fetch(&set, "(UID BODYSTRUCTURE)").await?.try_collect().await?;
            for fetch in &fetches {
                if let (Some(uid), Some(structure)) = (fetch.uid, fetch.bodystructure()) {
                    store.set_attachments(account, folder, uid, carries_file(structure))?;
                }
            }
            // The server no longer has the ones that did not answer; they are settled as "none".
            for uid in &unknown {
                if !fetches.iter().any(|f| f.uid == Some(*uid)) {
                    store.set_attachments(account, folder, *uid, false)?;
                }
            }
        }

        // Sent rows from before recipients were kept: whom the user wrote to decides who is a known sender.
        if store.folder_with_role(account, Role::Sent)?.as_deref() == Some(folder) {
            for _ in 0..20 {
                let unknown = store.unknown_recipients(account, folder, 300)?;
                if unknown.is_empty() {
                    break;
                }
                let set = unknown.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
                let fetches: Vec<Fetch> = session.uid_fetch(&set, "(UID BODY.PEEK[HEADER.FIELDS (TO CC)])").await?.try_collect().await?;
                for uid in &unknown {
                    // One the server no longer has is settled as "nobody".
                    let found = fetches.iter().find(|f| f.uid == Some(*uid)).and_then(|f| f.header()).and_then(|raw| MessageParser::default().parse_headers(raw));
                    store.set_recipients(account, folder, *uid, &found.map(|m| recipients(&m)).unwrap_or_default())?;
                }
            }
        }

        // Inbox rows from before header fields were kept: the screener checks them without the body.
        if store.folder_with_role(account, Role::Inbox)?.as_deref() == Some(folder) {
            for _ in 0..20 {
                let unknown = store.unknown_headers(account, folder, 300)?;
                if unknown.is_empty() {
                    break;
                }
                let set = unknown.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
                let fetches: Vec<Fetch> = session.uid_fetch(&set, format!("(UID {HEADER_FIELDS})")).await?.try_collect().await?;
                for uid in &unknown {
                    let raw = fetches.iter().find(|f| f.uid == Some(*uid)).and_then(|f| f.header()).unwrap_or_default();
                    store.set_headers(account, folder, *uid, raw)?;
                }
            }
        }

        // Flags and deletions: nothing to ask when nothing changed; only what changed when only flags
        // did (anywhere in the folder); with QRESYNC, what changed and what was expunged, whatever came
        // or went; else those of the newest cached messages.
        // Once a run every flag is read again, whatever the server says changed: what differs here
        // without a change waiting to be sent (one lost before there was a record of it) is mended.
        let checked = self.checked.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(folder);
        let reconcile = match (changed_since, cached.seen.filter(|_| qresync)) {
            _ if !checked => store.uid_range(account, folder)?.map(|(lo, _, _)| (lo, format!("UID FETCH {lo}:* (UID FLAGS)"), true)),
            _ if untouched => None,
            (Some(modseq), _) => Some((1, format!("UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE {modseq})"), false)),
            (None, Some(before)) => Some((1, format!("UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE {} VANISHED)", before.modseq), false)),
            (None, None) => store.nth_newest_uid(account, folder, RECONCILE_WINDOW)?.or(store.uid_range(account, folder)?.map(|(lo, _, _)| lo)).map(|from| (from, format!("UID FETCH {from}:* (UID FLAGS)"), true)),
        };
        // `complete`: the answer lists every message from `from` up, so one missing from it is gone.
        if let Some((from, command, complete)) = reconcile {
            // What is missing from the answer is forgotten here, so only a complete one counts.
            // Messages the server says were expunged (QRESYNC's VANISHED) count as flagged deleted; only
            // those this computer has matter.
            let highest = store.uid_range(account, folder)?.map_or(0, |(_, hi, _)| hi);
            let fetches: Vec<(u32, Vec<Flag>)> = answered(session, &command, |r| match r {
                Response::Fetch(_, attributes) => {
                    let uid = attributes.iter().find_map(|a| match a { AttributeValue::Uid(uid) => Some(*uid), _ => None })?;
                    let flags = attributes.iter().find_map(|a| match a { AttributeValue::Flags(f) => Some(f.iter().map(|f| Flag::from(f.to_string())).collect()), _ => None });
                    Some(vec![(uid, flags.unwrap_or_default())])
                }
                Response::Vanished { uids, .. } => Some(uids.iter().flat_map(|r| *r.start()..=(*r.end()).min(highest)).map(|uid| (uid, vec![Flag::Deleted])).collect()),
                _ => None,
            })
            .await?
            .into_iter()
            .flatten()
            .collect();
            // One flagged deleted is gone as if expunged.
            // Where the server keeps no keywords, the pins and labels made here stay as they are.
            let keywords = takes_keywords(&selected.permanent_flags);
            let local = store.flags_since(account, folder, from)?;
            let kept: std::collections::HashMap<u32, &Flags> = local.iter().map(|(uid, f)| (*uid, f)).collect();
            let server: std::collections::HashMap<u32, Flags> = fetches
                .iter()
                .filter(|(_, flags)| !flags.contains(&Flag::Deleted))
                .map(|(uid, flags)| {
                    let has = |flag: Flag| flags.contains(&flag);
                    let (pinned, labels) = match kept.get(uid) {
                        Some(here) if !keywords => (here.pinned, here.labels.clone()),
                        _ => (has(Flag::Custom(PINNED.into())), labels(flags.iter().cloned())),
                    };
                    (*uid, Flags { unread: !has(Flag::Seen), pinned, starred: has(Flag::Flagged), labels })
                })
                .collect();
            let deleted: std::collections::HashSet<u32> = fetches.iter().filter(|(_, flags)| flags.contains(&Flag::Deleted)).map(|(uid, _)| *uid).collect();
            let gone: Vec<u32> = local.iter().filter(|(uid, _)| if complete { !server.contains_key(uid) } else { deleted.contains(uid) }).map(|(uid, _)| *uid).collect();
            // One being written now keeps what it was set to here.
            let writing = self.writing.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            let changed: Vec<(u32, Flags)> = local
                .iter()
                .filter(|(uid, _)| !writing.contains(&(folder.to_owned(), *uid)))
                .filter_map(|(uid, flags)| server.get(uid).filter(|s| *s != flags).map(|s| (*uid, s.clone())))
                .collect();
            self.drop_files(folder, &gone);
            store.remove_uids(account, folder, &gone)?;
            store.set_flags_by_uid(account, folder, &changed)?;
        }
        self.checked.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(folder.to_owned());

        // One more chunk of older history.
        let mut floor = cached.floor_uid.unwrap_or(1);
        for _ in 0..20 {
            if floor <= 1 {
                break;
            }
            let start = floor.saturating_sub(BACKFILL_SPAN).max(1);
            let older = Self::fetch_headers(session, &format!("{start}:{}", floor - 1), true, structure).await?;
            store.add_headers(account, folder, &older)?;
            floor = start;
            store.set_floor(account, folder, floor)?;
            if !older.is_empty() {
                break;
            }
        }
        // Kept only now that everything above went through: an interrupted sync compares in full next time.
        store.set_seen(account, folder, now)?;
        let have = store.uid_range(account, folder)?.map_or(0, |(_, _, count)| count);
        Ok(SyncReport { remaining: if floor <= 1 { 0 } else { selected.exists.saturating_sub(have) }, quota: None })
    }
}

impl ImapSource {
    /// Downloads one batch of `pending` messages of `folder` into the vault. Returns how many arrived.
    async fn download_batch(&self, folder: &str, pending: &[beavermail_store::Pending]) -> Result<(), MailError> {
        let uids = pending.iter().map(|p| p.uid.to_string()).collect::<Vec<_>>().join(",");
        let mut state = self.state.lock().await;
        let session = state.session(&self.config).await?;
        let result = async {
            session.examine(folder).await?;
            let fetches: Vec<Fetch> = session.uid_fetch(&uids, "(UID BODY.PEEK[])").await?.try_collect().await?;
            Ok(fetches)
        }
        .await;
        let fetches = result.map_err(|e| state.failed(e))?;
        drop(state);
        for fetch in &fetches {
            let (Some(uid), Some(raw)) = (fetch.uid, fetch.body()) else { continue };
            let path = self.file_of(&self.account, folder, uid)?;
            self.files.write(&path, raw)?;
            if let Some(id) = self.store.id_of(&self.account, folder, uid)?
                && let Ok(body) = self.readable(raw)
            {
                index(&self.store, id, &Location { account: self.account.clone(), folder: folder.to_owned(), uid }, body.as_ref())?;
            }
            self.store.mark_stored(&self.account, folder, uid)?;
        }
        Ok(())
    }
}

/// Why a sync step failed: the connection (drop it) or the local archive (keep it).
enum SyncError {
    Imap(async_imap::error::Error),
    Archive(MailError),
}

impl From<async_imap::error::Error> for SyncError {
    fn from(e: async_imap::error::Error) -> Self {
        Self::Imap(e)
    }
}

impl From<MailError> for SyncError {
    fn from(e: MailError) -> Self {
        Self::Archive(e)
    }
}

/// What the download says it is doing while it reads the messages already stored.
pub const READING: &str = "Reading downloaded mail";

/// Makes a stored message searchable and lists the files the attachment library shows, from its
/// [`ImapSource::readable`] body; `None` (encrypted to a key not here) is read again when the user's
/// keys change. What is decrypted is indexed too: the archive is as protected as the vault keeps it.
fn index(store: &Store, id: MessageId, at: &Location, body: Option<&MessageBody>) -> Result<(), MailError> {
    let Some(body) = body else { return store.mark_sealed(id) };
    store.set_preview(id, &body.text)?;
    store.set_attachments(&at.account, &at.folder, at.uid, !body.attachments.is_empty())?;
    store.set_files(id, &body.attachments.iter().filter(|file| in_library(file)).cloned().collect::<Vec<_>>())?;
    store.index_body(id, &body.text)
}

/// Whether a file belongs in the attachment library: not an invitation, a signature or a key, which
/// mail programs attach by themselves.
fn in_library(file: &Attachment) -> bool {
    let mime = file.mime.to_ascii_lowercase();
    let extension = file.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    let technical = ["text/calendar", "application/ics", "application/pgp-signature", "application/pgp-keys", "application/pkcs7-signature", "application/x-pkcs7-signature"];
    !technical.contains(&mime.as_str()) && !["ics", "asc", "sig", "p7s"].contains(&extension.as_str())
}

/// The files of a message: those attached, and the pictures its `html` shows in the text. A picture
/// with a `Content-ID` that the HTML does not show is attached: nothing else would tell it is there.
fn files(message: &mail_parser::Message<'_>, html: Option<&str>) -> (Vec<Attachment>, Vec<Embedded>) {
    let shown = html.map(shown_ids).unwrap_or_default();
    let (mut attached, mut embedded) = (Vec::new(), Vec::new());
    for (index, part) in message.attachments().enumerate() {
        let marked = part.content_disposition().is_some_and(|d| d.ctype().eq_ignore_ascii_case("attachment"));
        let picture = part.content_type().is_some_and(|c| c.ctype().eq_ignore_ascii_case("image"));
        let cid = part.content_id().filter(|id| picture && shown.contains(*id));
        if !(marked || picture || part.attachment_name().is_some()) {
            continue;
        }
        let file = Attachment {
            index: index as u32,
            name: file_name(part, index),
            mime: part.content_type().map_or_else(|| "application/octet-stream".to_owned(), |c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream"))),
            size: part.contents().len() as u64,
        };
        if let Some(cid) = cid {
            embedded.push(Embedded { cid: cid.to_owned(), file: file.clone(), bytes: part.contents().into() });
        }
        if marked || cid.is_none() {
            attached.push(file);
        }
    }
    (attached, embedded)
}

/// The `Content-ID`s of the `cid:` addresses in `html`.
fn shown_ids(html: &str) -> std::collections::HashSet<String> {
    // Lower-casing ASCII keeps every byte where it was, so the offsets found apply to `html` too.
    html.to_ascii_lowercase()
        .match_indices("cid:")
        .filter_map(|(at, _)| {
            let url = &html[at..];
            let end = url.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '>' | ')')).unwrap_or(url.len());
            beavermail_core::content_id(&url[..end])
        })
        .collect()
}

/// The name of attachment number `index`: the sender's, or a made-up one, which for a picture says its
/// format so that it opens.
fn file_name(part: &mail_parser::MessagePart<'_>, index: usize) -> String {
    if let Some(name) = part.attachment_name() {
        return name.to_owned();
    }
    let format = part.content_type().filter(|c| c.ctype().eq_ignore_ascii_case("image")).and_then(|c| c.subtype()).map(str::to_ascii_lowercase);
    match format.as_deref() {
        Some(format @ ("png" | "jpeg" | "gif" | "webp" | "bmp" | "tiff")) => format!("picture-{}.{format}", index + 1),
        _ => format!("attachment-{}", index + 1),
    }
}

/// The name and decoded bytes of attachment number `index` of a complete message.
fn attachment_data(raw: &[u8], index: u32) -> Result<(String, Vec<u8>), MailError> {
    let message = MessageParser::default().parse(raw).ok_or(MailError::NotFound)?;
    let part = message.attachment(index).ok_or(MailError::NotFound)?;
    Ok((file_name(part, index as usize), part.contents().to_vec()))
}

/// The line the original message's header block gets below a reply, as Outlook writes it in plain text.
const RULE: &str = "________________________________";
/// Where a `<blockquote>` starts and ends, kept through the conversion to text (private-use characters).
const QUOTE_IN: char = '\u{E000}';
const QUOTE_OUT: char = '\u{E001}';

/// The text of a message that has only HTML. mail-parser's conversion ends a line only at `<br>` and
/// `</p>`, but web mail puts each line in a `<div>`: so a line break goes before every block's end too.
/// What sets an earlier message apart is kept as plain-text mail does: a quote as `> ` lines, a rule
/// (`<hr>`, or a block with a top border like Outlook's "From: / Sent:" header) as a line of its own.
fn html_text(html: &str) -> String {
    const BLOCKS: [&str; 12] = ["div", "li", "tr", "h1", "h2", "h3", "h4", "h5", "h6", "blockquote", "table", "pre"];
    // Lower-casing ASCII keeps every byte where it was, so the offsets found apply to `html` too.
    let lower = html.to_ascii_lowercase();
    let mut marked = String::with_capacity(html.len() + 256);
    let (mut copied, mut after_block) = (0, None);
    for (at, _) in lower.match_indices('<') {
        let tag = &lower[at + 1..];
        let end = tag.find('>').map_or(lower.len(), |e| at + e + 2);
        let add = if let Some(closing) = tag.strip_prefix('/') {
            let name = closing.split(|c: char| c == '>' || c.is_ascii_whitespace()).next().unwrap_or_default();
            if !BLOCKS.contains(&name) {
                continue;
            }
            // Blocks inside blocks end together: one line break for them all.
            let nested = after_block.is_some_and(|e: usize| e <= at && lower[e..at].trim().is_empty());
            after_block = Some(end);
            let mut add = if nested { String::new() } else { "<br>".to_owned() };
            if name == "blockquote" {
                add.push(QUOTE_OUT);
            }
            add
        } else {
            match tag.split(|c: char| c == '>' || c == '/' || c.is_ascii_whitespace()).next().unwrap_or_default() {
                // Right after a block's end the line is already broken.
                "blockquote" if after_block.is_some_and(|e: usize| e <= at && lower[e..at].trim().is_empty()) => QUOTE_IN.to_string(),
                "blockquote" => format!("<br>{QUOTE_IN}"),
                "hr" => format!("<br><br>{RULE}<br>"),
                _ if top_border(&lower[at..end]) => format!("<br><br>{RULE}<br>"),
                _ => continue,
            }
        };
        if !add.is_empty() {
            marked.push_str(&html[copied..at]);
            marked.push_str(&add);
            copied = at;
        }
    }
    marked.push_str(&html[copied..]);
    let text = mail_parser::decoders::html::html_to_text(&marked);
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    for line in text.split('\n') {
        // Marks at the start of a line count for it, the rest from the next line on.
        let mut rest = line.trim_start();
        while let Some(mark) = rest.chars().next().filter(|c| matches!(*c, QUOTE_IN | QUOTE_OUT)) {
            depth = if mark == QUOTE_IN { depth + 1 } else { depth.saturating_sub(1) };
            rest = rest[mark.len_utf8()..].trim_start();
        }
        let quoted = depth;
        let words: String = rest.chars().filter(|c| !matches!(*c, QUOTE_IN | QUOTE_OUT)).collect();
        for mark in rest.chars().filter(|c| matches!(*c, QUOTE_IN | QUOTE_OUT)) {
            depth = if mark == QUOTE_IN { depth + 1 } else { depth.saturating_sub(1) };
        }
        if words.trim().is_empty() && line.chars().any(|c| matches!(c, QUOTE_IN | QUOTE_OUT)) {
            continue; // a line that only held marks
        }
        let line = if line.starts_with(|c| matches!(c, QUOTE_IN | QUOTE_OUT)) || quoted > 0 { words.as_str() } else { line };
        out.push_str(format!("{}{}", "> ".repeat(quoted), line.trim_end()).trim_end_matches(' '));
        out.push('\n');
    }
    // Never more than one empty line in a row.
    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    out.trim().to_owned()
}

/// A tag whose style draws a line above it, as the header of the message below a reply.
fn top_border(tag: &str) -> bool {
    let Some(at) = tag.find("border-top:") else { return false };
    let value = tag[at + "border-top:".len()..].trim_start();
    let value = &value[..value.find([';', '"', '\'']).unwrap_or(value.len())];
    !value.is_empty() && !value.starts_with("none") && !value.starts_with("hidden") && !value.starts_with('0')
}

/// The text, recipients and threading headers of a complete message.
fn parse_body(raw: &[u8]) -> Result<MessageBody, MailError> {
    let message = MessageParser::default().parse(raw).ok_or(MailError::NotFound)?;
    // Sealed, its parts are only the encryption's version line and data: nothing to show as text.
    let sealed = message.root_part().content_type().is_some_and(|c| c.ctype().eq_ignore_ascii_case("multipart") && c.subtype().is_some_and(|s| s.eq_ignore_ascii_case("encrypted")));
    let html = message.html_bodies().find_map(|part| match &part.body {
        mail_parser::PartType::Html(html) => Some(html.to_string()),
        _ => None,
    });
    let (attachments, embedded) = files(&message, html.as_deref());
    Ok(MessageBody {
        attachments,
        embedded,
        text: match message.text_part(0) {
            _ if sealed => String::new(),
            Some(part) if part.is_text_html() => html_text(part.text_contents().unwrap_or_default()),
            _ => message.body_text(0).map(|t| t.into_owned()).unwrap_or_default(),
        },
        to: addresses(message.to()),
        cc: addresses(message.cc()),
        reply_to: addresses(message.reply_to()),
        message_id: message.message_id().unwrap_or_default().to_owned(),
        html,
        references: ids(message.references()),
        auth: trace_headers(raw).iter().filter(|(n, _)| n == "authentication-results").map(|(_, v)| auth_result(v)).collect(),
        spam: trace_headers(raw).iter().any(|(n, v)| spam_verdict(n, v)),
        spam_tests: trace_headers(raw).iter().flat_map(|(n, v)| spam_tests(n, v)).collect(),
        unsubscribe: trace_headers(raw).iter().filter(|(n, _)| n == "list-unsubscribe").flat_map(|(_, v)| unsubscribe_links(v)).collect(),
        one_click: trace_headers(raw).iter().any(|(n, v)| n == "list-unsubscribe-post" && v.replace(' ', "").eq_ignore_ascii_case("List-Unsubscribe=One-Click")),
        signature: None, // checked by the source, which knows the sender's keys
        encryption: None,
        calendar: calendar_part(&message),
    })
}

/// The first `text/calendar` part of a message, inline or attached (`.ics`), as text.
fn calendar_part(message: &mail_parser::Message<'_>) -> Option<String> {
    message
        .parts
        .iter()
        .find(|part| {
            let calendar = part.content_type().is_some_and(|c| c.ctype().eq_ignore_ascii_case("text") && c.subtype().is_some_and(|s| s.eq_ignore_ascii_case("calendar")));
            calendar || part.attachment_name().is_some_and(|n| n.to_ascii_lowercase().ends_with(".ics"))
        })
        .map(|part| String::from_utf8_lossy(part.contents()).into_owned())
        .filter(|text| text.contains("BEGIN:VCALENDAR"))
}

/// The `<…>` links of a `List-Unsubscribe` value that a mail client may use: `https:` and `mailto:`.
fn unsubscribe_links(value: &str) -> Vec<String> {
    value
        .split('<')
        .skip(1)
        .filter_map(|part| part.split_once('>'))
        .map(|(link, _)| link.split_whitespace().collect::<String>())
        .filter(|link| ["https:", "mailto:"].iter().any(|s| link.get(..s.len()).is_some_and(|p| p.eq_ignore_ascii_case(s))))
        .collect()
}

/// The keyword a pin is kept under on the server, where it takes keywords of its own.
const PINNED: &str = "$Pinned";

/// The mailbox lets clients set keywords of their own (`\*` in its permanent flags) or knows the pin.
/// The IMAP flag an [`Op`] sets or clears, and which: `None` for one that moves or deletes.
fn flag_of(op: &Op) -> Option<(String, bool)> {
    match op {
        Op::Seen(on) => Some(("\\Seen".to_owned(), *on)),
        Op::Starred(on) => Some(("\\Flagged".to_owned(), *on)),
        Op::Pinned(on) => Some((PINNED.to_owned(), *on)),
        Op::Label(keyword, on) => Some((keyword.clone(), *on)),
        _ => None,
    }
}

/// Sets or clears `flag` of message `uid` in the selected folder. A keyword (a pin, a label) stays on
/// this computer where the server takes none of its own.
async fn store_flag(session: &mut Session<Stream>, permanent: &[Flag<'_>], uid: &str, flag: &str, on: bool) -> Result<(), async_imap::error::Error> {
    if !flag.starts_with('\\') && !takes_keywords(permanent) {
        return Ok(());
    }
    done(session, &format!("UID STORE {uid} {}FLAGS.SILENT ({flag})", if on { "+" } else { "-" })).await
}

fn takes_keywords(permanent: &[Flag<'_>]) -> bool {
    permanent.iter().any(|f| matches!(f, Flag::MayCreate) || matches!(f, Flag::Custom(k) if k == PINNED))
}

/// The authserv-id of the account's own server, from its latest messages as (sender, header fields):
/// the server that receives the mail writes its `Authentication-Results` on top of any the message
/// came with, so the name on top of nearly all of them, from many senders, is its own. A sender can
/// write anything, but not on top, and not on everyone's mail. `None` while too few messages say.
fn own_auth_server(rows: &[(String, Vec<u8>)]) -> Option<String> {
    let mut seen: std::collections::HashMap<String, (usize, std::collections::HashSet<&str>)> = std::collections::HashMap::new();
    let mut total = 0;
    for (from, raw) in rows {
        let Some(top) = trace_headers(raw).into_iter().find(|(n, _)| n == "authentication-results") else { continue };
        let name = auth_result(&top.1).server;
        total += 1;
        // Microsoft's servers write no name: their first field is already a check.
        if name.is_empty() || name.contains('=') {
            continue;
        }
        let entry = seen.entry(name).or_default();
        entry.0 += 1;
        entry.1.insert(from.rsplit('@').next().unwrap_or(""));
    }
    let (name, (count, senders)) = seen.into_iter().max_by_key(|(_, (count, _))| *count)?;
    (total >= 5 && count * 10 >= total * 9 && senders.len() >= 5).then_some(name)
}

/// The header lines of a message as (lower-case name, unfolded value), in order.
fn trace_headers(raw: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(raw);
    let end = text.find("\r\n\r\n").or_else(|| text.find("\n\n")).unwrap_or(text.len());
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in text[..end].lines() {
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = headers.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
        } else if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    headers
}

/// A spam filter's header that says the message is spam: SpamAssassin's `X-Spam-Status: Yes` and
/// `X-Spam-Flag: YES`, or Exim's `X-Spam-Bar` with five or more `+` (one per point, the usual threshold).
fn spam_verdict(name: &str, value: &str) -> bool {
    match name {
        "x-spam-status" => value.trim_start().to_ascii_lowercase().starts_with("yes"),
        "x-spam-flag" => value.trim().eq_ignore_ascii_case("yes"),
        "x-spam-bar" => value.chars().filter(|c| *c == '+').count() >= 5,
        _ => false,
    }
}

/// The rule names a SpamAssassin header reports: `tests=A,B` in `X-Spam-Status`, or the "points
/// RULE_NAME" lines of `X-Spam-Report`.
fn spam_tests(name: &str, value: &str) -> Vec<String> {
    let rule = |w: &str| w.len() >= 3 && w.contains('_') && w.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    match name {
        "x-spam-status" => value.split_once("tests=").map(|(_, t)| t.split_whitespace().next().unwrap_or("").split(',').filter(|w| rule(w)).map(str::to_owned).collect()).unwrap_or_default(),
        "x-spam-report" => {
            let words: Vec<&str> = value.split_whitespace().collect();
            words.windows(2).filter(|w| w[0].parse::<f32>().is_ok() && rule(w[1])).map(|w| w[1].to_owned()).collect()
        }
        _ => Vec::new(),
    }
}

/// An `Authentication-Results` value: "server; spf=pass smtp.mailfrom=a@b; dkim=fail header.d=b".
fn auth_result(value: &str) -> AuthResult {
    let mut parts = value.split(';');
    let server = parts.next().unwrap_or("").split_whitespace().next().unwrap_or("").trim_end_matches('.').to_lowercase();
    let checks = parts
        .filter_map(|part| {
            let mut words = part.split_whitespace();
            let (method, result) = words.next()?.split_once('=')?;
            // The domain the check is about: the signer of a DKIM signature, the From domain of DMARC, the envelope sender of SPF.
            let domain = words
                .filter_map(|w| w.split_once('='))
                .find_map(|(k, v)| match (k.to_ascii_lowercase().as_str(), method.to_ascii_lowercase().as_str()) {
                    ("header.d", "dkim") | ("header.from", "dmarc") | ("smtp.mailfrom", "spf") | ("smtp.helo", "spf") => Some(v),
                    _ => None,
                })
                .map(|v| v.trim_matches(['"', '<', '>']).rsplit('@').next().unwrap_or("").to_lowercase())
                .unwrap_or_default();
            Some(AuthCheck { method: method.to_lowercase(), result: result.trim_matches(['(', ')']).to_lowercase(), domain })
        })
        .collect();
    AuthResult { server, checks }
}

impl ImapSource {
    /// The complete message from the server.
    /// A whole message, for the user to read, over the reader's connection.
    async fn download(&self, at: &Location) -> Result<Vec<u8>, MailError> {
        let started = std::time::Instant::now();
        let mut state = self.reader.lock().await;
        state.session(&self.config).await?; // a new connection has no folder chosen
        let connected = started.elapsed();
        let chosen = state.folder.as_deref() == Some(&at.folder);
        let session = state.session.as_mut().expect("just connected");
        let result = async {
            // The folder is chosen again when it was not, or when the message is not found where it was
            // chosen before (mail arrived since).
            for choose in if chosen { [false, true] } else { [true, false] } {
                if choose {
                    session.examine(&at.folder).await?;
                }
                let fetches: Vec<Fetch> = session.uid_fetch(at.uid.to_string(), "BODY.PEEK[]").await?.try_collect().await?;
                if let Some(raw) = fetches.iter().find_map(|f| f.body().map(<[u8]>::to_vec)) {
                    return Ok(Some(raw));
                }
                if choose {
                    break;
                }
            }
            Ok(None)
        }
        .await;
        log::debug!("download: connection ready at {connected:.0?}, fetched at {:.0?}{}", started.elapsed(), if chosen { ", folder already chosen" } else { "" });
        let raw = result.map_err(|e| state.failed(e))?;
        state.folder = Some(at.folder.clone());
        raw.ok_or(MailError::NotFound)
    }
}

impl MailSource for ImapSource {
    async fn cached_mailboxes(&self) -> Result<Vec<Mailbox>, MailError> {
        Ok(self.store.folders(&self.account)?.into_iter().map(|f| Mailbox { name: f.name, unread: f.unread, role: f.role, total: f.total, stored: f.stored, delimiter: f.delimiter }).collect())
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<Hit>, MailError> {
        self.store.search(&self.account, query, limit)
    }

    async fn search_server(&self, query: &str, limit: usize, progress: &Progress, found: &(dyn Fn(Vec<Hit>) + Send + Sync)) -> Result<(), MailError> {
        use std::sync::atomic::Ordering::Relaxed;
        if self.config.local {
            return Ok(());
        }
        let Some((folders, criteria)) = self.store.server_search(&self.account, query)? else { return Ok(()) };
        progress.total.store(folders.len() as u32, Relaxed);
        for folder in folders {
            if progress.cancel.load(Relaxed) {
                return Ok(());
            }
            progress.set_activity(folder.as_str());
            let mut state = self.state.lock().await;
            let session = state.session(&self.config).await?;
            let asked = async {
                session.examine(&folder).await?;
                let structured = self.structured(&folder);
                let mut uids: Vec<u32> = session.uid_search(&criteria).await?.into_iter().collect();
                // The highest UIDs are the latest to arrive: the newest, near enough.
                uids.sort_unstable_by(|a, b| b.cmp(a));
                uids.truncate(limit);
                let missing: Vec<String> = uids.iter().filter(|u| matches!(self.store.id_of(&self.account, &folder, **u), Ok(None))).map(u32::to_string).collect();
                let headers = if missing.is_empty() { Vec::new() } else { Self::fetch_headers(session, &missing.join(","), true, structured).await? };
                Ok::<_, async_imap::error::Error>((uids, headers))
            };
            // IMAP cannot take back a command: stopping drops the connection, made again when next needed.
            let stopped = async {
                while !progress.cancel.load(Relaxed) {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            };
            let answer = tokio::select! {
                answer = asked => Some(answer),
                () = stopped => None,
            };
            let Some(answer) = answer else {
                state.session = None;
                return Ok(());
            };
            let (uids, headers) = answer.map_err(|e| state.failed(e))?;
            drop(state);
            self.store.add_headers(&self.account, &folder, &headers)?;
            let hits = self.store.found(&self.account, &folder, &uids)?;
            if !hits.is_empty() {
                found(hits);
            }
            progress.done.fetch_add(1, Relaxed);
        }
        Ok(())
    }

    async fn mailboxes(&self) -> Result<Vec<Mailbox>, MailError> {
        if self.config.local {
            self.local_folders()?;
            return self.cached_mailboxes().await;
        }
        let mut state = self.state.lock().await;
        let result = async {
            let session = state.session(&self.config).await?;
            let listed: Vec<(String, Role, Option<char>)> = answered(session, "LIST \"\" *", |r| match r {
                Response::MailboxData(MailboxDatum::List(list)) if !list.name_attributes.contains(&NameAttribute::NoSelect) => {
                    Some((list.name.to_string(), role_of(&list.name_attributes), list.delimiter.as_deref().and_then(|d| d.chars().next())))
                }
                _ => None,
            })
            .await
            .map_err(imap_error)?;
            // The separator comes with each folder (RFC 9051 6.3.9); a "." is part of a name where it is "/".
            let delimiters: std::collections::HashMap<String, Option<char>> = listed.iter().map(|(name, _, d)| (name.clone(), *d)).collect();
            let mut folders: Vec<(String, Role)> = listed.into_iter().map(|(name, role, _)| (name, role)).collect();
            // Every account has an Inbox: a list without one (a server still starting) is not taken
            // as every folder gone, which would forget them and their messages here.
            if !folders.iter().any(|(n, _)| n.eq_ignore_ascii_case("INBOX")) {
                return Err(backend("the server listed no Inbox"));
            }
            folders.sort_by_key(|(n, _)| (n != "INBOX", n.clone()));
            resolve_roles(&mut folders);
            // The server's subscriptions say which folders are shown; one refusing to tell keeps the
            // choice known here.
            let command = if state.list_subscribed { "LIST (SUBSCRIBED) \"\" *" } else { "LSUB \"\" *" };
            let session = state.session(&self.config).await?;
            if let Ok(subscribed) = answered(session, command, |r| match r {
                Response::MailboxData(MailboxDatum::List(list)) => Some(list.name.to_string()),
                _ => None,
            })
            .await
            {
                self.no_subscriptions.store(subscribed.is_empty(), std::sync::atomic::Ordering::Relaxed);
                *self.hidden.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = unsubscribed(&folders, &delimiters, &subscribed);
            }
            *self.listed.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = folders.iter().map(|(n, r)| (n.clone(), *r, delimiters.get(n).copied().flatten())).collect();
            // A folder the app needs (Inbox, Sent…) is never hidden.
            let hidden = self.hidden.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            folders.retain(|(name, role)| *role != Role::Other || !hidden_by(name, delimiters.get(name).copied().flatten(), &hidden));
            let mut mailboxes = Vec::with_capacity(folders.len());
            for (name, role) in &folders {
                let status = session.status(name, "(UNSEEN MESSAGES)").await.map_err(imap_error)?;
                let delimiter = delimiters.get(name).copied().flatten();
                mailboxes.push(Mailbox { name: name.clone(), unread: status.unseen.unwrap_or(0), role: *role, total: status.exists, stored: 0, delimiter });
            }
            Ok((folders, mailboxes))
        }
        .await;
        match result {
            Ok((folders, mut mailboxes)) => {
                // A folder no longer listed (hidden here, or gone from the server) leaves no files behind.
                for gone in self.store.folders(&self.account)?.into_iter().filter(|row| !folders.iter().any(|(n, _)| *n == row.name)) {
                    let _ = self.files.remove_dir(&folder_path(&self.account, &gone.name));
                }
                self.store.set_folders(&self.account, &folders)?;
                for m in &mut mailboxes {
                    self.store.set_total(&self.account, &m.name, m.total)?;
                    self.store.set_delimiter(&self.account, &m.name, m.delimiter)?;
                }
                // The counts of what is stored come from the archive, the rest from the server.
                for row in self.store.folders(&self.account)? {
                    if let Some(m) = mailboxes.iter_mut().find(|m| m.name == row.name) {
                        m.stored = row.stored;
                    }
                }
                Ok(mailboxes)
            }
            Err(e) => {
                state.session = None;
                Err(e)
            }
        }
    }

    async fn messages(&self, mailbox: &str) -> Result<Vec<MessageSummary>, MailError> {
        self.store.messages(&self.account, mailbox)
    }

    async fn sync(&self, mailbox: &str) -> Result<SyncReport, MailError> {
        if self.config.local {
            return Ok(SyncReport::default()); // nothing changes anywhere else
        }
        self.sync_folder(mailbox).await
    }

    async fn watch(&self, mailbox: &str, changed: &(dyn Fn() + Send + Sync), stop: &std::sync::atomic::AtomicBool) -> Result<(), MailError> {
        use std::sync::atomic::Ordering::Relaxed;
        use std::time::Duration;
        if self.config.local {
            return Ok(());
        }
        // Its own connection: IDLE keeps one busy for as long as it runs.
        let mut session = connect_in_time(&self.config).await?;
        let idle_supported = session.capabilities().await.map_err(backend)?.has_str("IDLE");
        session.examine(mailbox).await.map_err(backend)?;
        // Some networks drop quiet connections after five minutes; IDLE is renewed before that.
        let renew = Duration::from_secs(4 * 60);
        while !stop.load(Relaxed) {
            if !idle_supported {
                // No IDLE: wait, then ask, and tell the caller to look again.
                let mut waited = Duration::ZERO;
                while waited < self.poll_interval && !stop.load(Relaxed) {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    waited += Duration::from_millis(250);
                }
                if !stop.load(Relaxed) {
                    session.noop().await.map_err(backend)?;
                    changed();
                }
                continue;
            }
            let mut idle = session.idle();
            idle.init().await.map_err(backend)?;
            // The waiting future borrows `idle`; it ends with this block so that `done()` can take it.
            let response = {
                let (waiting, interrupt) = idle.wait_with_timeout(renew);
                tokio::pin!(waiting);
                let mut interrupt = Some(interrupt);
                loop {
                    tokio::select! {
                        response = &mut waiting => break response.map_err(backend)?,
                        () = tokio::time::sleep(Duration::from_millis(250)) => {
                            if stop.load(Relaxed) {
                                interrupt.take(); // dropping the source ends the wait
                            }
                        }
                    }
                }
            };
            if matches!(response, async_imap::extensions::idle::IdleResponse::NewData(_)) {
                changed();
            }
            session = idle.done().await.map_err(backend)?;
        }
        let _ = session.logout().await;
        Ok(())
    }

    async fn download(&self, keep: Keep, progress: &Progress) -> Result<(), MailError> {
        use std::sync::atomic::Ordering::Relaxed;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        // Searching the text needs it indexed, whatever is kept offline.
        self.index_stored(progress).await?;
        if progress.cancel.load(Relaxed) {
            return Ok(());
        }
        if self.config.local {
            return Ok(());
        }
        let Some(since) = keep.since(now) else { return Ok(()) };
        // The Spam folder's headers, not its bodies: what the server set aside teaches the spam checks.
        if let Some(junk) = self.store.folder_with_role(&self.account, Role::Junk)? {
            progress.set_activity(format!("Checking {junk}"));
            self.sync_folder(&junk).await?;
        }
        let mut folders: Vec<String> = self.store.folders(&self.account)?.into_iter().filter(|f| !matches!(f.role, Role::Junk | Role::Trash)).map(|f| f.name).collect();
        folders.sort_by_key(|n| n != "INBOX");

        // The folders must be known far enough back before there is anything to count.
        for folder in &folders {
            progress.set_activity(format!("Checking {folder}"));
            loop {
                if progress.cancel.load(Relaxed) {
                    return Ok(());
                }
                let report = self.sync_folder(folder).await?;
                let oldest = self.store.oldest_timestamp(&self.account, folder)?;
                if report.remaining == 0 || oldest.is_some_and(|t| t < since) {
                    break;
                }
            }
        }
        let mut total = 0;
        for folder in &folders {
            total += self.store.count_pending(&self.account, folder, since)?;
        }
        progress.total.store(total, Relaxed);
        progress.done.store(0, Relaxed);

        for folder in &folders {
            progress.set_activity(format!("Downloading {folder}"));
            loop {
                while progress.paused.load(Relaxed) && !progress.cancel.load(Relaxed) {
                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                }
                if progress.cancel.load(Relaxed) {
                    return Ok(());
                }
                let pending = self.store.pending(&self.account, folder, since, Self::BATCH_MESSAGES)?;
                // A batch ends at the byte limit; a single large message is a batch of its own.
                let mut bytes = 0u64;
                let batch: Vec<_> = pending
                    .iter()
                    .take_while(|p| {
                        let fits = bytes == 0 || bytes + u64::from(p.size) <= Self::BATCH_BYTES;
                        bytes += u64::from(p.size);
                        fits
                    })
                    .copied()
                    .collect();
                if batch.is_empty() {
                    break;
                }
                self.download_batch(folder, &batch).await?;
                // A message the server no longer has (deleted meanwhile) must not be asked for forever;
                // the next sync removes it from the list.
                for p in &batch {
                    self.store.mark_stored(&self.account, folder, p.uid)?;
                }
                progress.done.fetch_add(batch.len() as u32, Relaxed);
            }
        }
        progress.set_activity("");
        Ok(())
    }

    async fn body(&self, id: MessageId) -> Result<MessageBody, MailError> {
        /// For the diagnostic log, once the message is kept: how long reading it took, and keeping it.
        struct Logged(MessageId, std::time::Instant, std::time::Duration);
        impl Drop for Logged {
            fn drop(&mut self) {
                log::debug!("message {}: read in {:.0?}, kept in {:.0?}", self.0.0, self.2, self.1.elapsed() - self.2);
            }
        }
        let at = self.store.locate(id)?.ok_or(MailError::NotFound)?;
        let path = self.file_of(&at.account, &at.folder, at.uid)?;
        // A file that cannot be read (damaged, written under another key, or the vault is locked) is
        // downloaded again.
        let opening = std::time::Instant::now();
        match self.files.read(&path) {
            Ok(Some(raw)) => {
                let opened = opening.elapsed();
                let body = self.read(&raw);
                log::debug!("message {}: file opened in {opened:.0?}, read in {:.0?}", id.0, opening.elapsed() - opened);
                return body;
            }
            Ok(None) => {}
            Err(e) => log::warn!("message {}: its stored file cannot be read ({e}), so it is downloaded again", id.0),
        }
        let started = std::time::Instant::now();
        let raw = self.download(&at).await?;
        log::debug!("message {}: downloaded in {:.0?}, {} bytes", id.0, started.elapsed(), raw.len());
        let parsing = std::time::Instant::now();
        let body = self.read(&raw)?;
        let parsed = parsing.elapsed();
        let _logged = Logged(id, parsing, parsed);
        // Not being able to keep the file (a locked vault) must not stop the message from opening.
        if let Err(e) = self.files.write(&path, &raw) {
            log::warn!("message {}: cannot be kept on this computer ({e}), so it is downloaded at every opening", id.0);
            return Ok(body);
        }
        // Recorded and indexed after the message is shown: the database may be busy with the
        // background download, and the reader need not wait for it.
        let readable = (!matches!(body.encryption, Some(Encryption::NoKey(_) | Encryption::Failed(..)))).then(|| body.clone());
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            store.mark_stored(&at.account, &at.folder, at.uid)?;
            index(&store, id, &at, readable.as_ref())
        });
        Ok(body)
    }

    async fn attachment(&self, id: MessageId, index: u32) -> Result<(String, Vec<u8>), MailError> {
        let raw = self.source(id).await?;
        // An attachment of an encrypted message is in the decrypted content, which is where its index points.
        let plain = match beavermail_crypto::decrypt(&raw, &self.own_keys(), &[]).or_else(|| beavermail_crypto::decrypt_smime(&raw, &self.own_certificates())) {
            Some(beavermail_crypto::Opened::Message(plain, _)) => plain,
            _ => raw,
        };
        // Signed in one piece, the attachments are inside the signature.
        match beavermail_crypto::unwrap_signed(&plain, &[]) {
            Some((content, _)) => attachment_data(&content, index),
            None => attachment_data(&plain, index),
        }
    }

    async fn save_draft(&self, id: &str, raw: Vec<u8>) -> Result<(), MailError> {
        let folder = self.own_folder(Role::Drafts).await?;
        let mut state = self.state.lock().await;
        let session = state.session(&self.config).await?;
        let result = async {
            append_creating(session, &folder, "(\\Draft \\Seen)", &raw).await?;
            session.select(&folder).await?;
            let found = session.uid_search(format!("HEADER X-BeaverMail-Draft {id}")).await?;
            // The newest copy is the one just stored; any older copies of the same draft are dropped.
            let newest = found.iter().max().copied();
            let older: Vec<u32> = found.into_iter().filter(|u| Some(*u) != newest).collect();
            if !older.is_empty() {
                let set = older.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
                done(session, &format!("UID STORE {set} +FLAGS.SILENT (\\Deleted)")).await?;
                // Without UIDPLUS the copies stay flagged as deleted, which clients hide.
                let _ = done(session, &format!("UID EXPUNGE {set}")).await;
            }
            Ok::<Vec<u32>, async_imap::error::Error>(older)
        }
        .await;
        let older = result.map_err(|e| state.failed(e))?;
        drop(state);
        self.drop_files(&folder, &older);
        self.store.remove_uids(&self.account, &folder, &older)
    }

    async fn saved_drafts(&self) -> Result<Vec<String>, MailError> {
        let Some(folder) = self.folder_with_role(Role::Drafts).await? else { return Ok(Vec::new()) };
        let mut state = self.state.lock().await;
        let session = state.session(&self.config).await?;
        let result = async {
            session.select(&folder).await?;
            // An empty string matches every message carrying the header (RFC 3501, SEARCH HEADER).
            let found = session.uid_search("HEADER X-BeaverMail-Draft \"\"").await?;
            if found.is_empty() {
                return Ok(Vec::new());
            }
            let set = found.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
            let fetches: Vec<Fetch> = session.uid_fetch(&set, "(UID BODY.PEEK[HEADER.FIELDS (X-BEAVERMAIL-DRAFT)])").await?.try_collect().await?;
            Ok::<Vec<String>, async_imap::error::Error>(fetches.iter().filter_map(|f| draft_id(f.header()?)).collect())
        }
        .await;
        result.map_err(|e| state.failed(e))
    }

    async fn delete_draft(&self, id: &str) -> Result<(), MailError> {
        let Some(folder) = self.folder_with_role(Role::Drafts).await? else { return Ok(()) };
        let mut state = self.state.lock().await;
        let session = state.session(&self.config).await?;
        let result = async {
            session.select(&folder).await?;
            let found: Vec<u32> = session.uid_search(format!("HEADER X-BeaverMail-Draft {id}")).await?.into_iter().collect();
            if !found.is_empty() {
                let set = found.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
                done(session, &format!("UID STORE {set} +FLAGS.SILENT (\\Deleted)")).await?;
                let _ = done(session, &format!("UID EXPUNGE {set}")).await;
            }
            Ok::<Vec<u32>, async_imap::error::Error>(found)
        }
        .await;
        let found = result.map_err(|e| state.failed(e))?;
        drop(state);
        self.drop_files(&folder, &found);
        self.store.remove_uids(&self.account, &folder, &found)
    }

    async fn save_sent(&self, raw: Vec<u8>) -> Result<(), MailError> {
        let sent = self.own_folder(Role::Sent).await?;
        let mut state = self.state.lock().await;
        let session = state.session(&self.config).await?;
        let result = append_creating(session, &sent, "(\\Seen)", &raw).await;
        result.map_err(|e| state.failed(e))
    }

    async fn set_unread(&self, id: MessageId, unread: bool) -> Result<(), MailError> {
        self.write(id, Op::Seen(!unread)).await
    }

    async fn set_label(&self, id: MessageId, keyword: &str, on: bool) -> Result<(), MailError> {
        // A keyword is an IMAP atom: nothing that would break the command.
        if keyword.is_empty() || keyword.chars().any(|c| c.is_whitespace() || c.is_control() || "(){%*\"\\]".contains(c)) {
            return Err(backend(format!("not a label name: {keyword}")));
        }
        self.write(id, Op::Label(keyword.to_owned(), on)).await
    }

    async fn set_starred(&self, id: MessageId, starred: bool) -> Result<(), MailError> {
        self.write(id, Op::Starred(starred)).await
    }

    async fn set_pinned(&self, id: MessageId, pinned: bool) -> Result<(), MailError> {
        self.write(id, Op::Pinned(pinned)).await
    }

    async fn archive(&self, id: MessageId) -> Result<(), MailError> {
        self.write(id, Op::Archive).await
    }

    async fn trash(&self, id: MessageId) -> Result<(), MailError> {
        self.write(id, Op::Trash).await
    }

    async fn move_to(&self, id: MessageId, role: Role) -> Result<(), MailError> {
        self.write(id, Op::Move(role)).await
    }

    async fn move_to_folder(&self, id: MessageId, folder: &str) -> Result<(), MailError> {
        self.write(id, Op::Folder(folder.to_owned())).await
    }

    async fn create_folder(&self, parent: Option<&str>, name: &str) -> Result<String, MailError> {
        let name = name.trim();
        let mut state = self.state.lock().await;
        let delimiter = self.delimiter(&mut state).await?;
        check_name(name, delimiter)?;
        let full = match (parent, delimiter) {
            (None, _) => folder_name::encode(name),
            (Some(parent), Some(d)) => format!("{parent}{d}{}", folder_name::encode(name)),
            (Some(_), None) => return Err(backend("this server keeps no folders inside others")),
        };
        let folders = self.store.folders(&self.account)?;
        if folders.iter().any(|f| f.name.eq_ignore_ascii_case(&full)) {
            return Err(backend(format!("there is a folder {name} already")));
        }
        if self.config.local {
            if parent.is_some_and(|p| !folders.iter().any(|f| f.name == p)) {
                return Err(backend("the folder it goes in is gone"));
            }
            let mut all: Vec<(String, Role)> = folders.into_iter().map(|f| (f.name, f.role)).collect();
            all.push((full.clone(), Role::Other));
            self.store.set_folders(&self.account, &all)?;
            self.store.set_delimiter(&self.account, &full, Some('/'))?;
            return Ok(full);
        }
        let created = state.session(&self.config).await?.create(&full).await;
        if let Err(e) = created {
            return Err(state.failed(e));
        }
        // Listed by clients that show subscribed folders only; a server without subscriptions is fine.
        let _ = state.session(&self.config).await?.subscribe(&full).await;
        Ok(full)
    }

    async fn rename_folder(&self, from: &str, name: &str) -> Result<String, MailError> {
        let name = name.trim();
        let folders = self.store.folders(&self.account)?;
        let folder = folders.iter().find(|f| f.name == from).ok_or_else(|| backend(format!("there is no folder {from} any more")))?;
        if folder.role != Role::Other {
            return Err(backend(KEEPS_NAME));
        }
        let mut state = self.state.lock().await;
        let delimiter = match folder.delimiter {
            Some(d) => Some(d),
            None => self.delimiter(&mut state).await?,
        };
        check_name(name, delimiter)?;
        // Where it is: only its own name changes.
        let to = match delimiter.and_then(|d| from.rfind(d).map(|at| (d, at))) {
            Some((d, at)) => format!("{}{d}{}", &from[..at], folder_name::encode(name)),
            None => folder_name::encode(name),
        };
        if to == from {
            return Ok(to);
        }
        if folders.iter().any(|f| f.name != from && f.name.eq_ignore_ascii_case(&to)) {
            return Err(backend(format!("there is a folder {name} already")));
        }
        self.move_folder(state, from, &to, delimiter).await
    }

    async fn trash_folder(&self, name: &str) -> Result<String, MailError> {
        let trash = self.folder_with_role(Role::Trash).await?.ok_or_else(|| backend("this account has no trash folder"))?;
        let folders = self.store.folders(&self.account)?;
        let folder = folders.iter().find(|f| f.name == name).ok_or_else(|| backend(format!("there is no folder {name} any more")))?;
        if folder.role != Role::Other {
            return Err(backend("the Inbox and the folders for sent mail, drafts, the archive, spam and the trash cannot be deleted"));
        }
        let mut state = self.state.lock().await;
        let delimiter = match folder.delimiter {
            Some(d) => d,
            None => self.delimiter(&mut state).await?.ok_or_else(|| backend("this server keeps no folders inside others, so none in the trash"))?,
        };
        if name.strip_prefix(&trash).is_some_and(|rest| rest.starts_with(delimiter)) {
            return Err(backend("the folder is in the trash already"));
        }
        // Its own name inside the trash, numbered when the trash holds one of that name already.
        let own = name.rfind(delimiter).map_or(name, |at| &name[at + delimiter.len_utf8()..]);
        let taken = |to: &str| folders.iter().any(|f| f.name.eq_ignore_ascii_case(to));
        let to = std::iter::once(format!("{trash}{delimiter}{own}"))
            .chain((2..).map(|n| format!("{trash}{delimiter}{own} {n}")))
            .find(|to| !taken(to))
            .expect("some number is free");
        self.move_folder(state, name, &to, Some(delimiter)).await
    }

    async fn delete_folder(&self, name: &str) -> Result<(), MailError> {
        let folders = self.store.folders(&self.account)?;
        let folder = folders.iter().find(|f| f.name == name).ok_or_else(|| backend(format!("there is no folder {name} any more")))?;
        if folder.role != Role::Other {
            return Err(backend("the Inbox and the folders for sent mail, drafts, the archive, spam and the trash cannot be deleted"));
        }
        // Those inside first, deepest first: a server may refuse a folder that still holds others.
        let mut doomed: Vec<&str> = match folder.delimiter {
            Some(d) => folders.iter().map(|f| f.name.as_str()).filter(|f| f.strip_prefix(name).is_some_and(|rest| rest.starts_with(d))).collect(),
            None => Vec::new(),
        };
        doomed.sort_by_key(|f| std::cmp::Reverse(f.len()));
        doomed.push(name);
        let mut state = self.state.lock().await;
        for folder in doomed {
            if !self.config.local {
                let deleted = state.session(&self.config).await?.delete(folder).await;
                if let Err(e) = deleted {
                    return Err(state.failed(e));
                }
                let _ = state.session(&self.config).await?.unsubscribe(folder).await;
            }
            self.store.forget_folder(&self.account, folder)?;
            let _ = self.files.remove_dir(&folder_path(&self.account, folder));
        }
        Ok(())
    }

    async fn erase(&self, id: MessageId) -> Result<(), MailError> {
        self.write(id, Op::Erase).await
    }

    async fn empty(&self, role: Role) -> Result<usize, MailError> {
        if !matches!(role, Role::Trash | Role::Junk) {
            return Err(backend("only Trash and Spam can be emptied"));
        }
        let folder = self.folder_with_role(role).await?.ok_or_else(|| backend(format!("this account has no {role:?} folder")))?;
        // Only what the user has seen listed: what arrived meanwhile is not erased unseen.
        let listed: Vec<u32> = self.store.flags_since(&self.account, &folder, 0)?.into_iter().map(|(uid, ..)| uid).collect();
        if self.config.local {
            self.drop_files(&folder, &listed);
            self.store.remove_uids(&self.account, &folder, &listed)?;
            return Ok(listed.len());
        }
        let mut state = self.state.lock().await;
        let session = state.session(&self.config).await?;
        let result = async {
            session.select(&folder).await?;
            // And what another client already deleted without expunging: not listed, but still counted.
            let mut uids = listed.clone();
            uids.extend(session.uid_search("DELETED").await?.into_iter().filter(|u| !listed.contains(u)));
            for chunk in uids.chunks(500) {
                let set = chunk.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
                done(session, &format!("UID STORE {set} +FLAGS.SILENT (\\Deleted)")).await?;
                done(session, &format!("UID EXPUNGE {set}")).await?;
            }
            Ok::<(), async_imap::error::Error>(())
        }
        .await;
        result.map_err(|e| state.failed(e))?;
        self.drop_files(&folder, &listed);
        self.store.remove_uids(&self.account, &folder, &listed)?;
        Ok(listed.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local() -> ImapSource {
        ImapSource::local(Arc::new(Store::in_memory().unwrap()), Arc::new(Vault::in_memory()))
    }

    fn mail(subject: &str, text: &str) -> Vec<u8> {
        format!("From: Alice <alice@example.com>\r\nTo: bob@example.org\r\nSubject: {subject}\r\nDate: Mon, 2 Nov 2026 10:00:00 +0000\r\nMessage-ID: <{subject}@example.com>\r\n\r\n{text}\r\n").into_bytes()
    }

    #[test]
    fn mail_encrypted_to_a_replaced_key_still_opens() {
        let account = Account { email: "alice@example.org".into(), ..Account::local() };
        let source = ImapSource::new(&account, String::new(), Arc::new(Store::in_memory().unwrap()), Arc::new(Vault::in_memory()));
        let old = beavermail_crypto::generate("Alice", "alice@example.org").unwrap();
        let raw = b"From: alice@example.org\r\nTo: bob@example.org\r\nSubject: Old\r\n\r\nstill readable\r\n";
        let sealed = beavermail_crypto::encrypt(raw, &old, &[beavermail_crypto::public_key(&old).unwrap()], &[]).unwrap();
        let current = beavermail_crypto::key_path("alice@example.org");
        source.files.write(&current, &beavermail_crypto::generate("Alice", "alice@example.org").unwrap()).unwrap();
        assert!(matches!(source.read(&sealed).unwrap().encryption, Some(Encryption::NoKey(_))));

        source.files.write(&beavermail_crypto::retired_dir(&current).join("1.key"), &old).unwrap();
        let body = source.read(&sealed).unwrap();
        assert!(matches!(body.encryption, Some(Encryption::Opened(_))));
        assert!(body.text.contains("still readable"));
        // Signed with the old key: still the user's own.
        assert!(matches!(body.signature, Some(beavermail_core::Signature { check: beavermail_core::SignatureCheck::Valid { .. }, .. })));
    }

    #[tokio::test]
    async fn an_encrypted_message_is_indexed_once_a_key_opens_it_and_its_files_reach_the_library() {
        let account = Account { email: "alice@example.org".into(), ..Account::local() };
        let source = ImapSource::new(&account, String::new(), Arc::new(Store::in_memory().unwrap()), Arc::new(Vault::in_memory()));
        let key = beavermail_crypto::generate("Alice", "alice@example.org").unwrap();
        let raw = "From: bob@example.org\r\nTo: alice@example.org\r\nSubject: Plans\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nthe secret harbour\r\n--b\r\nContent-Type: application/pdf; name=plan.pdf\r\nContent-Disposition: attachment; filename=plan.pdf\r\n\r\n%PDF\r\n--b\r\nContent-Type: text/calendar; name=invite.ics\r\nContent-Disposition: attachment; filename=invite.ics\r\n\r\nBEGIN:VCALENDAR\r\n--b--\r\n";
        let sealed = beavermail_crypto::encrypt(raw.as_bytes(), &key, &[beavermail_crypto::public_key(&key).unwrap()], &[]).unwrap();
        source.store.add_headers(&source.account, "INBOX", &[local_header(1, &sealed).unwrap()]).unwrap();
        source.files.write(&source.file_of(&source.account, "INBOX", 1).unwrap(), &sealed).unwrap();
        source.store.mark_stored(&source.account, "INBOX", 1).unwrap();

        let progress = Progress::default();
        progress.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        source.index_stored(&progress).await.unwrap();
        assert_eq!(source.store.unindexed(&source.account, 10).unwrap().len(), 1, "stopped before reading anything");
        let progress = Progress::default();
        source.index_stored(&progress).await.unwrap();
        assert_eq!((progress.done.load(std::sync::atomic::Ordering::Relaxed), progress.total.load(std::sync::atomic::Ordering::Relaxed)), (1, 1));
        assert!(source.store.search(&source.account, "harbour", 10).unwrap().is_empty(), "no key yet");
        assert!(source.store.library().unwrap().is_empty());

        source.files.write(&beavermail_crypto::key_path("alice@example.org"), &key).unwrap();
        source.store.retry_sealed().unwrap();
        source.index_stored(&progress).await.unwrap();
        assert_eq!(source.store.search(&source.account, "harbour", 10).unwrap().len(), 1);
        let files = source.store.library().unwrap();
        assert_eq!(files.iter().map(|f| f.file.name.as_str()).collect::<Vec<_>>(), ["plan.pdf"], "the invitation is not a file of the library");
        let (name, bytes) = source.attachment(files[0].message, files[0].file.index).await.unwrap();
        assert_eq!((name.as_str(), bytes.as_slice()), ("plan.pdf", b"%PDF".as_slice()));
    }

    #[tokio::test]
    async fn the_folders_on_this_computer_keep_read_and_find_their_mail() {
        let here = local();
        assert!(here.is_local());
        let kept = here.create_folder(None, "Kept").await.unwrap();
        let old = here.create_folder(Some(&kept), "2025").await.unwrap();
        assert_eq!(old, "Kept/2025");
        assert!(here.create_folder(None, "kept").await.is_err(), "a second folder of the same name");
        let id = here.keep(&old, &mail("invoice", "the total is due"), &Flags { unread: true, starred: true, ..Flags::default() }).unwrap();
        here.keep(&old, &mail("lunch", "see you"), &Flags::default()).unwrap();
        let listed = here.messages(&old).await.unwrap();
        assert_eq!(listed.len(), 2);
        let invoice = listed.iter().find(|m| m.id == id).unwrap();
        assert!(invoice.unread && invoice.starred);
        assert_eq!((invoice.address.as_str(), invoice.message_id.as_str()), ("alice@example.com", "invoice@example.com"));
        assert!(here.body(id).await.unwrap().text.contains("the total is due"));
        let found = here.search("total", 10).await.unwrap();
        assert_eq!(found.iter().map(|h| (h.message.id, h.folder.as_str())).collect::<Vec<_>>(), [(id, old.as_str())]);
        // Flags change here alone: there is no server to wait for.
        here.set_unread(id, false).await.unwrap();
        assert!(!here.messages(&old).await.unwrap().iter().find(|m| m.id == id).unwrap().unread);
        // Nothing to sync or watch, and no server behind it.
        assert_eq!(here.sync(&old).await.unwrap(), SyncReport::default());
        assert!(here.save_draft("d1", mail("draft", "x")).await.is_err());
        // Inbox, Archive and Trash are always there and stay: Delete goes to Trash, a folder too.
        let mut names: Vec<String> = here.mailboxes().await.unwrap().into_iter().map(|m| m.name).collect();
        names.sort();
        assert_eq!(names, ["Archive", "Inbox", "Kept", "Kept/2025", "Trash"]);
        assert!(here.delete_folder("Inbox").await.is_err() && here.rename_folder("Trash", "Bin").await.is_err());
        here.trash(id).await.unwrap();
        assert_eq!(here.messages("Trash").await.unwrap().len(), 1);
        assert_eq!(here.trash_folder(&old).await.unwrap(), "Trash/2025");
        assert_eq!(here.messages("Trash/2025").await.unwrap().len(), 1);
        let archived = here.messages("Trash").await.unwrap()[0].id;
        here.archive(archived).await.unwrap();
        assert_eq!(here.messages("Archive").await.unwrap().len(), 1);
        here.keep("Trash", &mail("old", "x"), &Flags::default()).unwrap();
        assert_eq!(here.empty(Role::Trash).await.unwrap(), 1);
        assert!(here.messages("Trash").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn mail_on_this_computer_moves_with_its_folders_and_is_deleted_for_good() {
        let here = local();
        let (a, b) = (here.create_folder(None, "A").await.unwrap(), here.create_folder(None, "B").await.unwrap());
        let id = here.keep(&a, &mail("plan", "first draft of the plan"), &Flags { starred: true, ..Flags::default() }).unwrap();
        here.move_to_folder(id, &b).await.unwrap();
        assert!(here.messages(&a).await.unwrap().is_empty());
        let moved = here.messages(&b).await.unwrap();
        assert_eq!(moved.len(), 1);
        assert!(moved[0].starred, "its flags go with it");
        assert!(here.body(moved[0].id).await.unwrap().text.contains("first draft"));
        // Renamed, its messages and their files follow.
        let inner = here.create_folder(Some(&b), "Inner").await.unwrap();
        let deep = here.keep(&inner, &mail("deep", "inside"), &Flags::default()).unwrap();
        let renamed = here.rename_folder(&b, "C").await.unwrap();
        assert_eq!(renamed, "C");
        assert!(here.body(deep).await.unwrap().text.contains("inside"));
        assert_eq!(here.messages("C/Inner").await.unwrap().len(), 1);
        // Deleted for good, alone or with its folder.
        here.erase(moved[0].id).await.unwrap();
        assert_eq!(here.messages("C").await.unwrap().len(), 0);
        here.delete_folder("C").await.unwrap();
        assert!(here.mailboxes().await.unwrap().iter().all(|m| m.name != "C"));
        assert!(here.keep("C", &mail("late", "x"), &Flags::default()).is_err(), "not into a folder that is gone");
    }

    #[test]
    fn a_draft_id_is_read_from_its_header() {
        assert_eq!(draft_id(b"X-BeaverMail-Draft: d-42\r\n\r\n").as_deref(), Some("d-42"));
        assert_eq!(draft_id(b"x-beavermail-draft:  d-7 \r\n").as_deref(), Some("d-7"));
        assert_eq!(draft_id(b"\r\n"), None);
    }

    #[test]
    fn an_earlier_message_below_a_reply_stays_apart() {
        let head = "From: alice@example.com\r\nTo: bob@example.org\r\nSubject: x\r\nMIME-Version: 1.0\r\nContent-Type: text/html; charset=utf-8\r\n\r\n";
        // A web mail's reply: the answer, then the original's header in a block with a top border.
        let html = r#"<html><body><div id="reply"> <div>Good morning Bob</div><div>I confirm</div><div>Alice</div></div><div id="header"><table width="100%"><tbody><tr><td><div style="border-right: none; border-top: 1pt solid rgb(181, 196, 223); padding: 3pt 0in 0in;"><div><b>From:</b> bob@example.org</div><div><b>Subject:</b> Invoice</div></div></td></tr></tbody></table> <br> </div><div><p>Hello,</p><p>the invoice is due.</p></div></body></html>"#;
        let text = parse_body(format!("{head}{html}\r\n").as_bytes()).unwrap().text;
        assert_eq!(text, format!("Good morning Bob\nI confirm\nAlice\n\n{RULE}\nFrom: bob@example.org\nSubject: Invoice\n\nHello,\nthe invoice is due."), "{text:?}");
        let html = "<div>Yes</div><div>On Monday Bob wrote:</div><blockquote><div>Can you?</div><blockquote><div>First</div></blockquote></blockquote><div style=\"border-top:none\">After</div>";
        let text = parse_body(format!("{head}{html}\r\n").as_bytes()).unwrap().text;
        assert_eq!(text, "Yes\nOn Monday Bob wrote:\n> Can you?\n> > First\nAfter", "{text:?}");
    }

    #[test]
    fn html_only_mail_keeps_its_lines() {
        let raw = b"From: alice@example.com\r\nTo: bob@example.org\r\nSubject: x\r\nMIME-Version: 1.0\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<html><body><div>Good morning Bob</div><DIV>I confirm the details</DIV><div><br></div><div><div>Regards</div></div><div>Alice</div><ul><li>one</li><li>two</li></ul><p>Done &amp; dusted</p></body></html>\r\n";
        let text = parse_body(raw).unwrap().text;
        assert_eq!(text, "Good morning Bob\nI confirm the details\n\nRegards\nAlice\none\ntwo\nDone & dusted", "{text:?}");
    }

    #[test]
    fn an_invitation_part_is_read_from_the_message() {
        let raw = "From: ada@example.org\r\nSubject: Invitation\r\nContent-Type: multipart/alternative; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nYou are invited\r\n--b\r\nContent-Type: text/calendar; method=REQUEST; charset=utf-8\r\n\r\nBEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:x\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n--b--\r\n";
        let body = parse_body(raw.as_bytes()).unwrap();
        assert!(body.calendar.as_deref().is_some_and(|c| c.contains("METHOD:REQUEST")));
        assert_eq!(parse_body(b"From: a@b.c\r\nSubject: x\r\n\r\nhello").unwrap().calendar, None);
    }

    const WITH_FILES: &str = "From: a@x.org\r\nSubject: files\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: multipart/related; boundary=\"r\"\r\n\r\n--r\r\nContent-Type: text/html\r\n\r\n<p>hi <img src=\"cid:logo\"></p>\r\n--r\r\nContent-Type: image/png\r\nContent-ID: <logo>\r\nContent-Disposition: inline\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0K\r\n--r--\r\n--b\r\nContent-Type: application/pdf; name=\"plan.pdf\"\r\nContent-Disposition: attachment; filename=\"plan.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\nSGVsbG8gd29ybGQ=\r\n--b\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=\"notes.txt\"\r\n\r\nremember\r\n--b--\r\n";

    #[test]
    fn attachments_are_listed_without_the_pictures_embedded_in_the_text() {
        let body = parse_body(WITH_FILES.as_bytes()).unwrap();
        let names: Vec<_> = body.attachments.iter().map(|a| (a.name.as_str(), a.mime.as_str(), a.size)).collect();
        assert_eq!(names, [("plan.pdf", "application/pdf", 11), ("notes.txt", "text/plain", 8)]);
        let [logo] = body.embedded.as_slice() else { panic!("{:?}", body.embedded) };
        assert_eq!((logo.cid.as_str(), logo.file.name.as_str(), &logo.bytes[..4]), ("logo", "picture-1.png", &b"\x89PNG"[..]));
        assert_eq!(body.files().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["plan.pdf", "notes.txt", "picture-1.png"]);
        assert_eq!(attachment_data(WITH_FILES.as_bytes(), logo.file.index).unwrap().1, logo.bytes.to_vec());
    }

    #[test]
    fn a_part_with_a_content_id_is_never_lost() {
        let read = |raw: &str| {
            let body = parse_body(raw.as_bytes()).unwrap();
            (body.attachments.iter().map(|a| a.name.clone()).collect::<Vec<_>>(), body.embedded.into_iter().map(|e| e.cid).collect::<Vec<_>>())
        };
        // The address may be percent-encoded, in capitals and without quotes.
        let encoded = WITH_FILES.replace("\"cid:logo\"", "CID:logo%40example.org").replace("<logo>", "<logo@example.org>");
        assert_eq!(read(&encoded).1, ["logo@example.org"]);
        // Not shown by the HTML: attached.
        let unused = WITH_FILES.replace("cid:logo", "cid:other");
        assert_eq!(read(&unused), (vec!["picture-1.png".to_owned(), "plan.pdf".into(), "notes.txt".into()], vec![]));
        // Shown, and marked as an attachment by its sender: both.
        let both = WITH_FILES.replace("Content-Disposition: inline", "Content-Disposition: attachment; filename=logo.png");
        assert_eq!(read(&both), (vec!["logo.png".to_owned(), "plan.pdf".into(), "notes.txt".into()], vec!["logo".to_owned()]));
        // A document with a Content-ID, as some programs give every part.
        let document = WITH_FILES.replace("Content-Disposition: attachment; filename=\"plan.pdf\"", "Content-ID: <plan>\r\nContent-Disposition: inline; filename=\"plan.pdf\"");
        assert_eq!(read(&document).0, ["plan.pdf", "notes.txt"]);
    }

    #[test]
    fn an_attachment_comes_back_decoded_by_its_position() {
        let first = body_index(WITH_FILES, "plan.pdf");
        let (name, bytes) = attachment_data(WITH_FILES.as_bytes(), first).unwrap();
        assert_eq!((name.as_str(), bytes.as_slice()), ("plan.pdf", &b"Hello world"[..]));
        assert!(matches!(attachment_data(WITH_FILES.as_bytes(), 99), Err(MailError::NotFound)));
    }

    fn body_index(raw: &str, name: &str) -> u32 {
        parse_body(raw.as_bytes()).unwrap().attachments.into_iter().find(|a| a.name == name).unwrap().index
    }

    #[test]
    fn the_senders_priority_and_the_labels_of_other_clients_are_read() {
        let level = |raw: &str| priority(&MessageParser::default().parse_headers(raw.as_bytes()).unwrap());
        assert_eq!(level("X-Priority: 1 (Highest)\r\nSubject: a\r\n\r\n"), 1);
        assert_eq!(level("X-Priority: 5 (Lowest)\r\nSubject: a\r\n\r\n"), -1);
        assert_eq!(level("Importance: High\r\nSubject: a\r\n\r\n"), 1);
        assert_eq!(level("X-Priority: 3 (Normal)\r\nSubject: a\r\n\r\n"), 0);
        assert_eq!(level("Subject: a\r\n\r\n"), 0);
        let flags = [Flag::Seen, Flag::Custom("$label1".into()), Flag::Custom("clients".into()), Flag::Custom("$Forwarded".into()), Flag::Custom("NonJunk".into()), Flag::Custom(PINNED.into()), Flag::Custom("$label9".into())];
        assert_eq!(labels(flags.into_iter()), "$label1 clients");
    }

    #[test]
    fn a_pin_goes_to_the_server_only_where_it_takes_keywords_of_its_own() {
        assert!(!takes_keywords(&[Flag::Seen, Flag::Flagged, Flag::Deleted]), "only the system flags: the pin stays here");
        assert!(takes_keywords(&[Flag::Seen, Flag::MayCreate]));
        assert!(takes_keywords(&[Flag::Custom(PINNED.into())]));
    }

    #[test]
    fn the_accounts_own_server_is_the_name_on_top_of_nearly_all_its_mail() {
        let mail = |from: &str, tops: &[&str]| {
            let headers: String = tops.iter().map(|t| format!("Authentication-Results: {t}; spf=pass smtp.mailfrom={from}\r\n")).collect();
            (from.to_owned(), format!("{headers}From: {from}\r\n\r\n").into_bytes())
        };
        let senders = ["a@one.com", "b@two.org", "c@three.net", "d@four.io", "e@five.de", "f@six.it", "g@seven.fr", "h@eight.es", "i@nine.nl", "j@ten.ch"];
        // What the sender wrote sits below the receiving server's own.
        let mut rows: Vec<_> = senders.iter().map(|s| mail(s, &["mx.google.com", "mx.sender.example"])).collect();
        assert_eq!(own_auth_server(&rows).as_deref(), Some("mx.google.com"));
        rows.push(mail("k@eleven.com", &["mx.attacker.io"]));
        assert_eq!(own_auth_server(&rows).as_deref(), Some("mx.google.com"), "one message in eleven does not change it");
        // A server that writes none: each message carries its sender's, and no name wins.
        let none: Vec<_> = senders.iter().enumerate().map(|(i, s)| mail(s, &[&format!("mx{i}.example")])).collect();
        assert_eq!(own_auth_server(&none), None);
        // One sender's newsletters, however many, are not the whole mailbox.
        let one: Vec<_> = (0..10).map(|_| mail("news@shop.com", &["mta.shop.com"])).collect();
        assert_eq!(own_auth_server(&one), None);
        assert_eq!(own_auth_server(&rows[..3]), None, "too few to say");
    }

    #[test]
    fn the_servers_authentication_results_and_spam_verdict_are_read_in_order() {
        let raw = "Authentication-Results: mail.example.org;\r\n\tdkim=pass header.d=Bank.com header.s=k1;\r\n\tspf=fail (reason) smtp.mailfrom=bounce@attacker.io;\r\n\tdmarc=pass (p=reject) header.from=bank.com\r\nAuthentication-Results: mx.attacker.io; dmarc=pass header.from=bank.com\r\nX-Spam-Status: Yes, score=9.1\r\nFrom: a@bank.com\r\nSubject: Authentication-Results: not a header\r\n\r\nAuthentication-Results: body text\r\n";
        let body = parse_body(raw.as_bytes()).unwrap();
        assert!(body.spam);
        assert_eq!(body.auth.len(), 2, "only header lines count, not the body");
        assert_eq!(body.auth[0].server, "mail.example.org");
        let checks: Vec<_> = body.auth[0].checks.iter().map(|c| (c.method.as_str(), c.result.as_str(), c.domain.as_str())).collect();
        assert_eq!(checks, [("dkim", "pass", "bank.com"), ("spf", "fail", "attacker.io"), ("dmarc", "pass", "bank.com")]);
        assert_eq!(body.auth[1].server, "mx.attacker.io");
        assert!(!parse_body(b"From: a@b.org\r\nX-Spam-Status: No, score=0\r\n\r\nhi").unwrap().spam);
    }

    #[test]
    fn a_hidden_folder_takes_its_subfolders_but_not_lookalikes() {
        let hidden = ["Work".to_owned(), "Old.2019".to_owned()];
        assert!(hidden_by("Work", Some('/'), &hidden) && hidden_by("Work/Clients", Some('/'), &hidden));
        assert!(!hidden_by("Workshop", Some('/'), &hidden), "only inside it, by the separator");
        assert!(!hidden_by("Work.Clients", Some('/'), &hidden), "a dot is part of a name where the separator is /");
        assert!(hidden_by("Old.2019.March", Some('.'), &hidden) && !hidden_by("Old.2020", Some('.'), &hidden));
    }

    #[test]
    fn folders_unsubscribed_elsewhere_start_hidden() {
        let folders: Vec<(String, Role)> = [("INBOX", Role::Inbox), ("Sent", Role::Sent), ("Work", Role::Other), ("Work/Old", Role::Other), ("Lists", Role::Other), ("Lists/Rust", Role::Other), ("Notes", Role::Other)].map(|(n, r)| (n.to_owned(), r)).into();
        let delimiters = folders.iter().map(|(n, _)| (n.clone(), Some('/'))).collect();
        let subscribed = ["INBOX", "Lists/Rust", "Notes"].map(str::to_owned);
        assert_eq!(unsubscribed(&folders, &delimiters, &subscribed), ["Work"], "Sent has a role, Lists holds a subscribed one, Work/Old goes with Work");
        assert!(unsubscribed(&folders, &delimiters, &[]).is_empty(), "no subscriptions kept: all shown");
    }

    #[test]
    fn list_unsubscribe_links_and_one_click_are_read() {
        let raw = "From: news@shop.example\r\nList-Unsubscribe: <mailto:leave@shop.example?subject=unsubscribe>,\r\n <https://shop.example/u?id=1>, <http://shop.example/plain>, <ftp://x>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\nhi";
        let body = parse_body(raw.as_bytes()).unwrap();
        assert_eq!(body.unsubscribe, ["mailto:leave@shop.example?subject=unsubscribe", "https://shop.example/u?id=1"], "plain http and other schemes are left out");
        assert!(body.one_click);
        let body = parse_body(b"From: a@b.org\r\nList-Unsubscribe-Post: List-Unsubscribe=Maybe\r\n\r\nhi").unwrap();
        assert!(body.unsubscribe.is_empty() && !body.one_click);
    }

    #[test]
    fn exims_spam_bar_and_spamassassins_rules_are_read() {
        let raw = "From: a@b.org\r\nX-Spam-Score: -7\r\nX-Spam-Bar: /\r\nX-Spam-Report: Spam detection software\r\n Content analysis details:   (-0.8 points, 5.0 required)\r\n  pts rule name              description\r\n ---- ---------------------- ----\r\n -3.0 RCVD_IN_VALIDITY_CERTIFIED RBL: Sender in Validity\r\n  0.0 SPF_FAIL               SPF: sender does not match SPF record (fail)\r\n\r\nhi";
        let body = parse_body(raw.as_bytes()).unwrap();
        assert!(!body.spam);
        assert_eq!(body.spam_tests, ["RCVD_IN_VALIDITY_CERTIFIED", "SPF_FAIL"]);
        assert!(parse_body(b"From: a@b.org\r\nX-Spam-Bar: ++++++\r\n\r\nhi").unwrap().spam);
        let status = parse_body(b"From: a@b.org\r\nX-Spam-Status: Yes, score=9.1 required=5.0 tests=BAYES_99,SPF_FAIL autolearn=no\r\n\r\nhi").unwrap();
        assert_eq!(status.spam_tests, ["BAYES_99", "SPF_FAIL"]);
    }

    #[test]
    fn roles_come_from_flags_then_names() {
        let mut folders = vec![
            ("INBOX".to_owned(), Role::Other),
            ("Sent Items".to_owned(), Role::Other),
            ("Old".to_owned(), Role::Archive), // flagged by the server
            ("Archive".to_owned(), Role::Other), // same name, but the flag wins
            ("Spam".to_owned(), Role::Other),
        ];
        resolve_roles(&mut folders);
        let roles: Vec<Role> = folders.into_iter().map(|(_, r)| r).collect();
        assert_eq!(roles, [Role::Inbox, Role::Sent, Role::Archive, Role::Other, Role::Junk]);
    }

}
