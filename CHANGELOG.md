# Changelog

What changed in each version of BeaverMail, newest first.

## 0.5.1 – 2026-12-11

### Added

- Pictures a message carries show in its text, in the original and the simplified view, without asking since nothing is fetched. Plain text lists them with the attachments, to open and save, and a forward takes them along.

### Fixed

- A picture or a document the sender placed in the text, but which the text does not show, is listed as an attachment, no longer lost.
- A message whose stylesheet does not load shows without it in the original view, no longer as a blank page.
- Three attachments or more go to the next line when they do not fit, no longer past the edge of the reader.
- Senders' names and subjects written in styled letters show in plain letters, no longer as empty squares, and the sender checks recognise a brand dressed up that way.

## 0.5.0 – 2026-12-05

### Added

- Saved searches: Save search… beside Search in keeps a search by name, listed under Saved searches at the top of the sidebar with the labels after them. A click searches again, Rename… and Delete are in its menu, Ctrl+K lists them, and one opened then changed can be updated or saved as a new one.
- Folders… in an account's menu and settings chooses the folders shown and downloaded, saved as the server's subscriptions; only the subscribed folders are shown, those with a role always.
- Contacts on this computer: an address book never synced, holding the contacts saved here before. Import contacts… reads a vCard file (any version) or a CSV from Google, Outlook or Thunderbird, Export… on a card saves it as a vCard, and contacts are moved or copied between address books from their menu, their card or by dragging.
- Contact cards ask before discarding unsaved changes, the birthday is picked as day, month and optional year and shown with the age, and the photo is changed on the avatar.
- Calendar, Tasks, Attachments and Contacts open in a tab of their own beside the message tabs, Ctrl+1 to Ctrl+5 (Cmd on macOS) go to each part of the app, and the tabs open when the app closes open again at the next start.
- Reminders of events and tasks: a system notification and a panel with Open, Snooze and Dismiss, those missed while the app was closed shown at the next start. They are set in the event dialog and the task's details, with a default for new events in Settings › Calendars.

### Changed

- An event's details open over the calendar beside it, and a double click opens it to change it. Today stands out in the week and the month, and the agenda shows each day's date.
- Closing the message tab shown goes back where it was opened from.
- A message moved counts and is listed at once in the folder it goes to, and a folder whose count changed on the server is brought up to date in the background, ready when opened.

### Fixed

- A message read here whose change never reached the server no longer stays unread there, counted in the Inbox and nowhere in the list: flag changes are sent again until the server confirms them, and every folder's flags are read again once a run.
- A connection the server closes in the middle of a command no longer reads as a complete answer: a folder is no longer emptied here, new mail no longer skipped, and a change cut short is sent again.
- Counts no longer go back for a moment after a move or emptying a folder.
- Emoji added to Unicode after 2015 show everywhere, no longer as an empty square.
- The simplified view lays out the cells of a row side by side, as a browser does.

## 0.4.1 – 2026-11-26

### Added

- Attachments, a section of its own on the rail: every file of the downloaded mail outside Trash and Spam, by kind and account, found by name, sender or subject, as a list or a grid of pictures, with a preview, Open, Save as and Go to message. Encrypted mail is read with your keys once downloaded, so its text is searchable and its files listed; one no key opens waits for the next key imported.
- Other addresses for an account (aliases), each with its own name and signature, in Settings › account › Other addresses. They are offered in From, which now shows every address with the name recipients will see, and an answer to mail written to an alias goes from it.
- Ctrl+, (Cmd+, on macOS) opens Settings.

### Changed

- A new OpenPGP key or S/MIME certificate no longer replaces the one before, which stays to open the mail encrypted to it; an older one imported (a backup of a replaced key) is added as an earlier key.
- Settings opens on Accounts, the first page in its list, and then on the last page shown.

## 0.4.0 – 2026-11-25

### Added

- Tasks, a section of its own beside Mail, Calendar and Contacts: lists over CalDAV, made here with New list when a server has none, shown as Today, Overdue, Next 7 days, All or one list, grouped by due date, with subtasks, labels, priority and notes edited in place. Tasks under No date or due the same day are put in order by dragging, and dragged onto another list to move them. A repeating task ticked leaves a done copy and moves on to its next date. Changes made offline are sent at the next connection and merged field by field with those made elsewhere. Overdue and today's tasks are counted on the rail.
- A message made into a task with T, Make a task… in its menu or the reader's toolbar: the title from the subject, the notes from its first lines, and a link back to it. Messages with a task show an icon, the task opens the message and closing it goes back to the task.

### Fixed

- Unread counts once a filter moves mail: the counts are asked of the server again, so the Inbox no longer counts a message moved into a subfolder. A folder with unread mail of its own has its name in bold, and a folded folder counts the unread of its subfolders, in an outlined pill when only they have any.
- Closing the app no longer waits for the calendars to finish syncing, and makes final a deletion still waiting for Undo; it waits, as for mail, only while changes to tasks are being sent.

## 0.3.0 – 2026-11-24

### Added

- An assistant in Settings › Assistant, with your own key for Anthropic, OpenAI or a local server speaking OpenAI's API (Ollama, LM Studio, llama.cpp), the models listed by the provider itself: Assistant in the message being written drafts the reply from the conversation or the message from an instruction, marked as written by it and never sent on its own; Summarise on a conversation of 4 messages or more, or on a long message. Before mail leaves it shows how much and where, unless told not to ask again, and what was sent is kept, encrypted like the mail, to read or delete in Settings.
- Server storage on each account's page, where the server sets limits (IMAP QUOTA): space used of the limit, and a warning mark on the account in the sidebar once it is 80, 90 (by default) or 95% full, or never. When Trash refuses mail because the mailbox is full, the messages can be deleted for good instead, after a confirmation.

### Removed

- Sign in with Google and Microsoft: Google asks a paid security assessment every year of any app reading Gmail, which an open-source project without budget cannot pay, and provider sign-in is dropped altogether. Gmail works over IMAP and SMTP with an app password; Microsoft accounts, which accept only their sign-in, are not supported. An account added with a sign-in still loads, to be given a password on its page.

### Fixed

- The text of a message sent only as HTML keeps its lines: web mail writes each in a block of its own, which ran together into one line in replies, forwards, the text view and search. The earlier message below a reply stays apart too: after a line, as Outlook and web mail set off its From / Sent header, or quoted with > when it was quoted in the message.

## 0.2.0 – 2026-11-11

### Added

- A right-click menu on the list's messages, acting on the picked ones or on its own row without opening it: open in a tab or in its folder, answer, mark, pin, star, label, move, archive, trash, Spam or Not spam, trust or block the sender, view the source.
- The message list ordered per folder, by date, sender or subject either way, pinned first; oldest first opens at the bottom.
- The list as cards or as a table of From, Subject and Date, with columns widened by dragging their edges; the message shown beside the list, below it or only in a tab.
- Appearance in Settings, with the density of the sidebars: Compact, Normal or Comfortable.
- Settings in a window that can be moved and resized, its place and size kept, closed with Esc or its X.
- A diagnostic log, turned on in Settings › Troubleshooting, that never holds the text, subject or addresses of a message.
- The text of a message selected from end to end: dragged up or down, kept while scrolling and extended with Shift+click; a word with a double click, a paragraph with three; Copy and Select all on a right click.
- The source of a message selected the same way, from beside a line too, and all of it with Ctrl+A.
- Search in the folder shown, its account or everywhere, picked from labels under the search box instead of typing in:all; a search that finds nothing offers to look everywhere. Searching every folder leaves out Spam and Trash; in:all looks there too. Typing in: lists the folders to pick from, Other folder… among the labels searches any one, in:sent, in:spam and the other usual folders find each account's whatever its server calls it, and in:testing finds a folder inside another by its own name.
- The data folder chosen in Settings › Stored mail, on another disk too: BeaverMail checks the room, starts again and moves everything there, going on after an interruption.
- Search on the server, beside the results or when nothing is found, for mail older than what is kept on this computer or never downloaded: folder by folder with its results shown as they come, stopped at once with Stop; what it finds is kept and opens like the rest.
- Archive into any folder of the account, chosen in its settings, and optionally into a folder for each year inside it, made when first needed.
- Search options beside the search box: from, to, subject, words, dates, attachment and unread as fields, written into the box as the words they stand for, and read back from it.
- Filters in Settings › Filters: rules on the sender, recipients, subject or attachments that move, star, label, mark as read or trash new mail in the Inbox as it arrives, in order, each stopping the rest when asked; Run now applies one to the mail already there, and Create filter… on a message starts one from its sender.
- Labels in Settings › Labels: the five standard ones renamed and recoloured, labels of your own made and deleted, names and colours kept on this computer; every label in the Label menu and in filters, 0 to take them all off, label:work in a search, and a Labels section in the sidebar showing each one's mail everywhere.
- Calendars in Settings: each server with its calendars, renamed, recoloured, made default or removed, its password changed once the server takes it, or all of it removed.
- Spell check while writing: words spelled wrong underlined, their spellings and Add to dictionary on a right click, the language chosen in Settings › Writing or per message; dictionaries from the system or downloaded on request; Check spelling (F7) going through the words marked one by one, to change, ignore or add each, optionally before sending.

### Changed

- On servers that keep mod-sequences (CONDSTORE: Gmail, Dovecot, Fastmail and others), a folder that did not change since the last sync is not asked again, and one where only flags changed is asked only for those, across the whole folder. Where the server offers QRESYNC too (Dovecot, Fastmail, Cyrus and others), it also names the messages deleted since, so deletions are known across the whole folder without comparing lists.
- Accounts in Settings › Accounts, a list that opens each account's page, instead of under the other pages.
- Settings › Encryption is now Secure mail, set apart from Stored mail, where mail on this computer is encrypted.
- Fewer false alarms in the spam checks.
- All inboxes, Suspicious and Spam get the menus of an account's own folders.
- Folders start folded in the sidebar, and those opened are remembered; a folder opened from anywhere shows in the sidebar.
- Settings chosen from drop-downs, each saying what its choice does.
- Scroll bars shown at rest wherever there is more to scroll.

### Fixed

- On an account whose server has no Drafts, Sent or Trash folder yet, the first draft, sent copy or deletion makes it, instead of failing; a folder the server says is missing when mail is saved or moved into it (NO [TRYCREATE]) is made and the mail goes in.
- Labels show in the table layout of the list too, as in the cards.
- A folder keeps syncing when the server describes one of its messages in a way that cannot be read, instead of the account showing as offline.
- With no encryption set, a server that signs in only over an encrypted connection gets no password, and says to choose STARTTLS or SSL/TLS instead of "sign-in refused".
- Messages open in a twentieth of a second: over a connection of their own, without waiting for the background download or its writes to the archive, and without checking again what was checked when they arrived.
- The window stays responsive while mail downloads: the list and the open message are no longer worked out again at every frame.
- Closing a message tab leaves the list where it was, instead of at the top.
- An account no longer shows as offline after its server ends a quiet session.
- A message deleted or moved no longer comes back in a list opened before the server has made the change.
- The unread counts follow a message read or moved from a search result or a tab, and are asked of the server again after each run of changes.
- A folder's message count drops at once when a message is deleted or moved, and comes back with Undo.
- Adding calendars or address books offers the login of any mail account, not only the first one's.
- A search word with an accented letter where in: would be no longer closes the app.
- A new event's Calendar list shows every calendar, by server and named with it, the read-only ones dimmed with the reason.

## 0.1.1 – 2026-10-23

### Added

- Move messages to any folder of their account: V, the command palette, the folder button in the reader, or by dragging them onto a folder. Undo works as for Archive.
- New folder, Rename and Delete folder from a folder's right-click menu, and New folder from the command palette.
- Deleting a folder moves it into Trash, with the folders inside it and their messages, from where it can be brought back. Only a folder already in Trash is deleted for good.
- Folders inside others are shown under them, and can be folded; a folded one counts the unread mail of those inside it.

### Changed

- Empty Trash also deletes the folders moved into it.
- Folder names with accented letters show as written.
- Menus list only what can be done in each folder, with more room around their text.

## 0.1.0 – 2026-10-23

First release.

- Mail over IMAP and SMTP, or with Google and Microsoft sign-in; several accounts and All inboxes.
- An encrypted archive on this computer, with full-text search, that works offline.
- Sender checks, held suspicious mail and a spam classifier; OpenPGP and S/MIME.
- Contacts over CardDAV and a calendar over CalDAV, with invitations answered from mail.
- Packages for Windows (installer and standalone), macOS and Linux (.deb and .tar.gz).
