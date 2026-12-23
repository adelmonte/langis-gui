//! The app's state, and how it talks to the langis backend: commands go
//! out, events come in on a thread that wakes the UI, and store reads run
//! on the backend's runtime and come back as [`Loaded`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use langis_core::keys::{self, KeySource};
use langis_core::{Backend, CallDevices, CallUpdate, Command, Config, ConnectionState, Event, HistoryProgress, ShareSource};
use langis_store::{Conversation, ConversationId, Message};

use crate::chat::ChatView;
use crate::settings::SettingsView;
use crate::i18n::tr;

/// Where the app is: before the backend runs, linking, or in the account.
pub enum Phase {
    /// A new data directory: how to keep its database key.
    Setup { passphrase: bool, first: String, second: String, error: Option<String> },
    /// A passphrase-protected data directory.
    Unlock { passphrase: String, error: Option<String> },
    /// The key is being made or derived and the backend started.
    Starting,
    /// No account yet: the QR code to scan, once it's here.
    Linking { url: Option<String>, error: Option<langis_core::LinkError>, qr: Option<egui::TextureHandle> },
    /// The phone scanned the code: the first sync runs until `Ready`.
    Syncing,
    Ready,
    /// The backend couldn't start.
    Failed(String),
}

/// A store read or check that finished on the backend's runtime.
pub enum Loaded {
    Found(crate::search::Found),
    Conversations(Vec<Conversation>),
    Messages { conversation: ConversationId, older: bool, messages: Vec<Message> },
    /// A message reread after it changed, with the number of that read.
    Message(Message, u64),
    Names(Vec<(String, String)>),
    /// Who's stopping a send (`(service id, name)`), and what to do after.
    Unverified { conversation: ConversationId, people: Vec<(String, String)>, then: PendingSend },
    Settings(Box<crate::settings::Snapshot>),
    Theme(Option<String>),
    /// Our notification settings: shown at all, and what they show.
    NotifyPrefs { on: bool, content: String, nav_collapsed: bool, sound: crate::sounds::Prefs },
    /// Our own profile name and photo.
    Me { name: Option<String>, photo: Option<String> },
    /// A desktop notification to show; a click on it opens `conversation`.
    Notify { title: String, body: String, conversation: Option<ConversationId> },
    /// Anything else: applied to the app as it comes.
    Apply(Box<dyn FnOnce(&mut App) + Send>),
    /// For the open chat.
    Chat(crate::chat::ChatLoaded),
    /// The reaction bar's emoji.
    Reactions(Vec<String>),
    LinkPreviews(bool),
    /// A chat's photos and videos, oldest first, for the viewer.
    Lightbox { conversation: ConversationId, message_id: i64, index: usize, items: Vec<crate::lightbox::Item> },
}

/// A send held until the user answers the safety number prompt.
#[derive(Clone, Debug)]
pub enum PendingSend {
    Command(Box<Command>),
    Retry(i64),
}

/// What started the backend: the started backend, or why it didn't.
type Started = Result<(Backend, futures::channel::mpsc::UnboundedReceiver<Event>), String>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Chats,
    Calls,
    Stories,
    Settings,
}

/// Desktop's Unread badges: count chats rather than messages, and count
/// muted chats.
#[derive(Clone, Copy, Debug)]
pub struct BadgePrefs {
    pub chats: bool,
    pub muted: bool,
}

impl Default for BadgePrefs {
    fn default() -> Self {
        Self { chats: false, muted: true }
    }
}

pub struct Toast {
    pub text: String,
    pub until: Instant,
    /// Desktop's toast button (Undo and the like): its label and what it sends.
    pub action: Option<(String, langis_core::Command)>,
}

pub struct SafetyPrompt {
    pub people: Vec<(String, String)>,
    pub then: PendingSend,
}

pub struct App {
    pub ctx: egui::Context,
    pub phase: Phase,
    pub data_dir: PathBuf,
    pub demo: bool,
    /// Kept so a demo's scratch directory lives as long as the app.
    _scratch: Option<tempfile::TempDir>,
    pub backend: Option<Backend>,
    started: Option<Receiver<Started>>,
    events: Option<Receiver<Event>>,
    loaded_tx: Sender<Loaded>,
    loaded: Receiver<Loaded>,

    pub aci: String,
    /// Our number, from `Event::Ready`.
    pub phone: Option<String>,
    pub connection: ConnectionState,
    /// Desktop's Unread badges settings, for the window's count.
    pub badge_prefs: BadgePrefs,
    /// The window title last set.
    title_shown: String,
    /// Desktop's system tray: the icon, and its settings (Minimize to
    /// system tray, Start minimized to tray).
    pub tray: Option<crate::tray::TrayIcon>,
    pub tray_prefs: (bool, bool),
    /// Desktop's media permissions: microphone, camera.
    pub media_perms: (bool, bool),
    /// The unread count the tray last showed.
    tray_shown: u32,
    /// Quit from the tray: closing really closes.
    quitting: bool,
    /// Desktop's Hide menu bar, and a menu of the bar open.
    pub hide_menu_bar: bool,
    pub menu_open: bool,
    /// This device was unlinked: Desktop's DialogRelink, until clicked.
    pub unlinked: bool,
    /// The phone linked another account than the data here's: Desktop's
    /// "Delete all data?" over the link screen, until answered.
    pub link_other_account: bool,
    pub history: Option<HistoryProgress>,
    /// The newest message to notify about while the server queue drains,
    /// shown once it's empty (Desktop's notifications stay disabled until
    /// `onEmpty`, then show only the latest).
    held_notify: Option<(ConversationId, i64, bool, bool)>,
    /// The desktop notifications still up, by chat, so reading a chat
    /// closes its own (Desktop's `NotificationService.removeBy`).
    shown_notifications: std::sync::Arc<std::sync::Mutex<HashMap<ConversationId, Vec<u32>>>>,
    pub tab: Tab,
    pub conversations: Vec<Conversation>,
    pub search: String,
    /// The chat list's message results for `search`.
    pub message_search: crate::search::Global,
    /// The chat header's search button was pressed.
    pub find_requested: bool,
    /// The header menu asked for select mode in the open chat.
    pub select_requested: bool,
    pub selected: Option<ConversationId>,
    pub chat: Option<ChatView>,
    pub names: HashMap<String, String>,
    /// Who is typing where, and since when they last said so.
    pub typing: HashMap<ConversationId, HashMap<String, Instant>>,
    /// The latest read asked for each changed message: reads run side by
    /// side and can finish out of order, so an older one is dropped rather
    /// than undo a newer status.
    message_reads: HashMap<i64, u64>,
    next_read: u64,
    pub call: Option<CallUpdate>,
    pub call_view: crate::call::CallView,
    /// Voice messages and audio files playing in the chat.
    pub audio: crate::audio::Audio,
    /// Photos at the size they're shown, let go when they're not.
    thumbs: std::sync::Arc<crate::thumbs::Thumbs>,
    last_evict: Instant,
    pub call_devices: CallDevices,
    pub share_sources: Option<Vec<ShareSource>>,
    /// Whether this desktop can share a screen at all (no portal: no
    /// Present button), once asked.
    pub share_available: Option<bool>,
    /// The user pressed Present and we're waiting for the sources.
    pub share_requested: bool,
    pub safety: Option<SafetyPrompt>,
    pub toasts: Vec<Toast>,
    pub settings: SettingsView,
    /// Settings > Backups and the backup media download.
    pub backups: crate::backups::BackupsView,
    /// The theme setting: "system", "light" or "dark".
    pub theme: String,
    pub focused: bool,
    /// Desktop notifications on, and what they show ("all", "name", "none").
    pub notify: (bool, String),
    /// The account's "While muted" and unread reminder settings, all set,
    /// for what a chat leaves to them.
    pub account_notify: langis_store::ChatNotify,
    /// Sounds, call notifications and the taskbar flash.
    pub sound: crate::sounds::Prefs,
    /// Files dropped on the window (winit doesn't hand egui Wayland's);
    /// `None` if the compositor has no data devices.
    pub drops: Option<crate::wayland_dnd::Drops>,
    /// Signal links and Show from later launches (`handoff`); `None` for
    /// the demo, or when another copy has the socket.
    handoff: Option<crate::handoff::Inbox>,
    /// Brings the window forward on Wayland; `None` elsewhere.
    activator: Option<crate::handoff::Activator>,
    /// A launch's activation token, used the frame after the window is
    /// shown (`Some(None)`: ask for one of our own).
    activate: Option<Option<String>>,
    /// A Signal link from the command line or a later launch, opened once
    /// the account is ready.
    pub pending_link: Option<String>,
    /// The signal.me link being looked up, to open its chat when found.
    pub link_lookup: Option<String>,
    /// Attachments downloading: (message id, index) to bytes received and
    /// the total, from langis's DownloadProgress.
    pub downloads: std::collections::HashMap<(i64, usize), (u64, u64)>,
    /// Attachments gone for good (Desktop's "This media is not
    /// available"), from langis's AttachmentUnavailable.
    pub unavailable: std::collections::HashSet<(i64, usize)>,
    /// Each person's first visible profile badge, as image files for the
    /// light and dark themes (Desktop draws it on their avatar).
    pub badges: std::collections::HashMap<String, (Option<String>, Option<String>)>,
    /// When the last frame ran, by the wall clock, to notice a sleep.
    last_tick: Option<std::time::SystemTime>,
    /// The composer's settings (Settings, Chats, Text input).
    pub input: InputPrefs,
    /// Desktop's collapsed nav tabs: the toggle moves into the list header.
    pub nav_collapsed: bool,
    momentum: crate::scroll::Momentum,
    /// Our profile name and photo, for the nav avatar and mentions of us.
    pub me: (String, Option<String>),
    /// The calls and stories tabs, chat details, dialogs and menus.
    pub panes: crate::panes::Panes,
    /// Desktop's chat colors: the default, each chat's and the custom ones.
    pub chat_colors: langis_store::ChatColors,
    /// Desktop's custom color editor, open.
    pub color_editor: Option<crate::chat_colors::Editor>,
    /// Desktop's "Close Signal and end the call?", open.
    pub confirm_close: bool,
    /// Closing for good: confirmed, or asked by a signal.
    closing: std::sync::Arc<std::sync::atomic::AtomicBool>,
    diag: crate::diag::Diag,
    /// The reaction bar's emoji (Desktop's preferred reactions).
    pub reactions: Vec<String>,
    /// The photo and video viewer, when open.
    pub lightbox: Option<crate::lightbox::Lightbox>,
    /// Link previews on (Settings, Chats).
    pub link_previews: bool,
    /// Missed calls not looked at yet: the Calls tab's badge.
    pub unseen_calls: u32,
    /// Unread messages mentioning us, by chat: the chat list's @ badge.
    pub unread_mentions: std::collections::HashMap<ConversationId, u32>,
    /// The chat list shows only unread chats (Desktop's search filter).
    pub unread_only: bool,
    /// The chat list's width as dragged (Desktop's preferred left pane
    /// width); shown snapped.
    pub left_width: f32,
    /// Emoji most recently used, newest first: the pickers' Recents.
    pub recent_emoji: Vec<String>,
    /// Stickers, GIFs and the sticker manager.
    pub fun: crate::fun::Fun,
}

/// The composer's settings.
#[derive(Clone, Copy, Debug)]
pub struct InputPrefs {
    /// Desktop's "Convert typed emoticons to emoji".
    pub auto_convert: bool,
    /// The selection's formatting toolbar.
    pub formatting: bool,
    pub skin_tone: Option<langis_emoji::SkinTone>,
    /// Spell check in the composer (Desktop's "Spell check text entered").
    pub spell: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, args: crate::Args) -> Self {
        let ctx = cc.egui_ctx.clone();
        ctx.add_plugin(crate::wlclip::Plugin::default());
        // Posters a crash left behind.
        crate::video::clear_posters();
        if args.minimized {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
        egui_extras::install_image_loaders(&ctx);
        let thumbs = crate::thumbs::Thumbs::install(&ctx);
        // The language first: the fonts follow it (a CJK one from the system).
        crate::i18n::set_locale(crate::i18n::resolve(&crate::i18n::saved()));
        crate::theme::install(&ctx);
        // The zoom keys save the zoom, as Desktop's do (`interaction.rs`).
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        let (loaded_tx, loaded) = channel();
        let link = args.link.clone();
        let (data_dir, scratch) = if args.demo {
            sweep_demo_dirs();
            let dir = tempfile::Builder::new().prefix("langis-gui-demo-").tempdir().expect("a scratch directory for the demo");
            (dir.path().to_owned(), Some(dir))
        } else {
            (args.data_dir.unwrap_or_else(default_data_dir), None)
        };
        let mut app = Self {
            ctx,
            phase: Phase::Starting,
            data_dir,
            demo: args.demo,
            _scratch: scratch,
            backend: None,
            started: None,
            events: None,
            loaded_tx,
            loaded,
            aci: String::new(),
            phone: None,
            connection: ConnectionState::Offline,
            badge_prefs: BadgePrefs::default(),
            title_shown: String::new(),
            tray: None,
            tray_prefs: (false, false),
            media_perms: (args.demo, args.demo),
            tray_shown: u32::MAX,
            quitting: false,
            hide_menu_bar: false,
            menu_open: false,
            unlinked: false,
            link_other_account: false,
            history: None,
            held_notify: None,
            shown_notifications: Default::default(),
            tab: Tab::Chats,
            conversations: Vec::new(),
            search: String::new(),
            message_search: Default::default(),
            find_requested: false,
            select_requested: false,
            selected: None,
            chat: None,
            names: HashMap::new(),
            typing: HashMap::new(),
            message_reads: HashMap::new(),
            next_read: 0,
            call: None,
            call_view: Default::default(),
            audio: Default::default(),
            thumbs,
            last_evict: Instant::now(),
            call_devices: Default::default(),
            share_sources: None,
            share_available: None,
            share_requested: false,
            safety: None,
            toasts: Vec::new(),
            settings: Default::default(),
            backups: Default::default(),
            theme: "system".into(),
            focused: true,
            notify: (true, "all".into()),
            // Desktop's `DEFAULT_NOTIFY_IF_MUTED`, `DEFAULT_SHOW_UNREAD_REMINDERS`.
            account_notify: langis_store::ChatNotify { calls: Some(false), mentions: Some(true), replies: Some(true), unread_reminders: Some(false) },
            nav_collapsed: false,
            momentum: Default::default(),
            me: (String::new(), None),
            panes: Default::default(),
            chat_colors: Default::default(),
            color_editor: None,
            confirm_close: false,
            closing: quit_on_signals(&cc.egui_ctx),
            diag: Default::default(),
            reactions: crate::actions::DEFAULT_REACTIONS.iter().map(|e| e.to_string()).collect(),
            lightbox: None,
            link_previews: true,
            unseen_calls: 0,
            recent_emoji: Vec::new(),
            unread_mentions: Default::default(),
            sound: Default::default(),
            last_tick: None,
            badges: Default::default(),
            downloads: Default::default(),
            unavailable: Default::default(),
            drops: crate::wayland_dnd::start(cc),
            handoff: None,
            activator: crate::handoff::Activator::new(cc),
            activate: None,
            pending_link: link,
            link_lookup: None,
            input: InputPrefs { auto_convert: true, formatting: true, skin_tone: None, spell: true },
            unread_only: false,
            left_width: 300.,
            fun: Default::default(),
        };
        let dir = &app.data_dir;
        if !app.demo && in_use(dir) {
            app.phase = Phase::Failed(ALREADY_RUNNING.into());
        } else if app.demo || dir.join("database.key").exists() {
            app.start(KeySource::File);
        } else if dir.join("database.salt").exists() {
            app.phase = Phase::Unlock { passphrase: String::new(), error: None };
        } else if dir.join("app.db").exists() || dir.join("signal.db").exists() {
            app.phase = Phase::Failed(format!(
                "{} has databases but no key for them (database.key or database.salt).",
                dir.display()
            ));
        } else {
            app.phase = Phase::Setup { passphrase: false, first: String::new(), second: String::new(), error: None };
        }
        // Later launches for this account hand their links here, unless
        // another copy has it (an older one, without the socket).
        if !app.demo && !matches!(&app.phase, Phase::Failed(why) if why == ALREADY_RUNNING) {
            let ctx = app.ctx.clone();
            match crate::handoff::listen(&crate::handoff::socket_for(&app.data_dir), move || ctx.request_repaint()) {
                Ok(inbox) => app.handoff = Some(inbox),
                Err(error) => tracing::warn!(%error, "not listening for links from other launches"),
            }
        }
        app
    }

    /// Finds or makes the database key and starts the backend, off the UI
    /// thread (deriving a passphrase's key takes a moment).
    pub fn start(&mut self, source: KeySource) {
        self.phase = Phase::Starting;
        let (tx, rx) = channel();
        let (dir, demo, ctx) = (self.data_dir.clone(), self.demo, self.ctx.clone());
        std::thread::spawn(move || {
            let started = keys::load_or_create(&dir, &source).map_err(|e| format!("{e:#}")).and_then(|(db_key, _)| {
                let config = Config {
                    data_dir: dir,
                    db_key,
                    device_name: device_name(),
                    demo,
                    former_data_dirs: Vec::new(),
                    call_lines: Default::default(),
                };
                Backend::start(config).map_err(|e| format!("{e:#}"))
            });
            let _ = tx.send(started);
            ctx.request_repaint();
        });
        self.started = Some(rx);
    }

    pub fn send(&self, command: Command) {
        if let Command::MarkRead { conversation } = &command {
            self.close_notifications(conversation);
        }
        if let Some(backend) = &self.backend {
            backend.send(command);
        }
    }

    /// Runs `read` against the store on the backend's runtime; its result
    /// comes back through [`App::poll`].
    /// Takes down the desktop notifications `conversation` has up, through
    /// the notification server's `CloseNotification`.
    fn close_notifications(&self, conversation: &ConversationId) {
        let Some(ids) = self.shown_notifications.lock().unwrap().remove(conversation) else { return };
        std::thread::spawn(move || {
            let Ok(conn) = zbus::blocking::Connection::session() else { return };
            for id in ids {
                let closed = conn.call_method(Some("org.freedesktop.Notifications"), "/org/freedesktop/Notifications", Some("org.freedesktop.Notifications"), "CloseNotification", &(id,));
                if let Err(error) = closed {
                    tracing::warn!(%error, "couldn't close a notification");
                }
            }
        });
    }

    pub fn load<F>(&self, read: impl FnOnce(langis_store::AppDb) -> F)
    where
        F: Future<Output = Option<Loaded>> + Send + 'static,
    {
        let Some(backend) = &self.backend else { return };
        let future = read(backend.db().clone());
        let (tx, ctx) = (self.loaded_tx.clone(), self.ctx.clone());
        // The task runs on the backend's runtime whether or not the handle is
        // awaited.
        drop(backend.spawn(async move {
            if let Some(loaded) = future.await {
                let _ = tx.send(loaded);
                ctx.request_repaint();
            }
        }));
    }

    pub fn toast(&mut self, text: impl Into<String>) {
        self.toasts.push(Toast { text: text.into(), until: Instant::now() + Duration::from_secs(4), action: None });
    }

    /// Archives or unarchives a chat, with Desktop's toast: "Chat archived"
    /// with Undo, or "Chat returned to inbox".
    pub fn set_archived(&mut self, conversation: ConversationId, archive: bool) {
        use langis_core::{ChatChange, Command};
        self.send(Command::SetChat { conversation: conversation.clone(), change: ChatChange::Archived(archive) });
        if archive {
            self.toast_action(tr("Chat archived"), tr("Undo"), Command::SetChat { conversation, change: ChatChange::Archived(false) });
        } else {
            self.toast("Chat returned to inbox");
        }
    }

    /// A toast with a button, e.g. "Undo", that sends `command`.
    pub fn toast_action(&mut self, text: impl Into<String>, label: impl Into<String>, command: langis_core::Command) {
        self.toasts.push(Toast { text: text.into(), until: Instant::now() + Duration::from_secs(6), action: Some((label.into(), command)) });
    }

    pub fn name(&self, service_id: &str) -> String {
        self.names.get(service_id).cloned().unwrap_or_else(|| tr("Unknown").into())
    }

    pub fn conversation(&self, id: &ConversationId) -> Option<&Conversation> {
        self.conversations.iter().find(|c| &c.id == id)
    }

    /// Takes in what came from the backend since the last frame.
    /// The window title with the unread count, as Desktop's
    /// `updateUnreadCount`: messages or chats, muted ones or not.
    fn update_title(&mut self, ctx: &egui::Context) {
        // Desktop's `countUnreadStats` leaves out, with muted chats, those
        // the notification profile on doesn't allow.
        let profile = crate::notification_profiles::active(self);
        let count: u32 = self
            .conversations
            .iter()
            .filter(|c| !c.archived && (self.badge_prefs.muted || (!c.muted && profile.is_none_or(|p| p.allowed_members.contains(&c.id)))))
            .map(|c| if self.badge_prefs.chats { u32::from(c.unread_count > 0 || c.marked_unread) } else { c.unread_count.max(u32::from(c.marked_unread)) })
            .sum();
        let title = if count > 0 { format!("langis ({count})") } else { "langis".to_owned() };
        if title != self.title_shown {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title_shown = title;
        }
        self.tray_frame(ctx, count);
    }

    /// Quits for real (the menu's or the tray's Quit).
    pub fn quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// Turns the tray icon on or off for the setting. Returns whether it is
    /// running; without a StatusNotifier host it stays off.
    pub fn set_tray(&mut self, ctx: &egui::Context, on: bool) -> bool {
        if on && self.tray.is_none() {
            self.tray = crate::tray::TrayIcon::start(ctx);
            self.tray_shown = u32::MAX;
        }
        if !on
            && let Some(t) = self.tray.take()
        {
            t.stop();
            self.show_window(ctx);
        }
        self.tray.is_some()
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        // Wayland has no unminimize or raise request. The activation token
        // brings the window forward; KWin also clears skipTaskbar and
        // focuses it, off the UI thread because D-Bus and a temporary
        // script file block.
        match self.activator.as_mut() {
            Some(activator) => activator.activate(None),
            None => {
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational));
            }
        }
        std::thread::spawn(|| {
            let _ = crate::kwin::set_hidden(false);
        });
    }

    pub fn hide_window(&mut self, ctx: &egui::Context) {
        // A Wayland toplevel cannot be unmapped or unminimized by the
        // client. A minimize is the fallback; KWin can also take it off the
        // taskbar. Its D-Bus work runs off the UI thread.
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        std::thread::spawn(|| {
            let _ = crate::kwin::set_hidden(true);
        });
    }

    /// The tray's requests, its count, and closing to the tray.
    fn tray_frame(&mut self, ctx: &egui::Context, count: u32) {
        let Some(tray) = self.tray.as_ref() else { return };
        let mut asked = Vec::new();
        while let Ok(e) = tray.events.try_recv() {
            asked.push(e);
        }
        for e in asked {
            match e {
                crate::tray::TrayEvent::Open => self.show_window(ctx),
                crate::tray::TrayEvent::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        if let Some(tray) = self.tray.as_ref()
            && self.tray_shown != count
        {
            tray.update(count);
            self.tray_shown = count;
        }
        // Desktop's Minimize to system tray: closing hides the window.
        // A signal's close (logout, shutdown) still quits.
        if self.tray_prefs.0
            && !self.quitting
            && !self.confirm_close
            && !self.closing.load(std::sync::atomic::Ordering::Relaxed)
            && ctx.input(|i| i.viewport().close_requested())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_window(ctx);
        }
    }

    /// DialogRelink clicked: the link screen, for a new QR code.
    pub fn relink(&mut self) {
        self.unlinked = false;
        self.conversations.clear();
        self.chat = None;
        self.selected = None;
        self.phase = Phase::Linking { url: None, error: None, qr: None };
        self.send(Command::Link);
    }

    pub fn poll(&mut self) {
        // A default skin tone chosen in an emoji picker, saved as Settings'.
        if let Some(tone) = crate::emoji_picker::take_tone_change() {
            self.input.skin_tone = tone;
            let i = tone.map(|t| langis_emoji::SkinTone::ALL.iter().position(|x| *x == t).unwrap_or(0) + 1).unwrap_or(0);
            crate::settings::write(self, crate::settings::SETTING_SKIN_TONE, i.to_string());
        }
        if let Some(rx) = &self.started
            && let Ok(started) = rx.try_recv()
        {
            self.started = None;
            match started {
                Ok((backend, events)) => self.attach(backend, events),
                Err(error) => {
                    // A wrong passphrase goes back to its prompt.
                    if error.contains("already in use") {
                        self.phase = Phase::Failed(ALREADY_RUNNING.into());
                    } else if error.contains("wrong passphrase") {
                        self.phase = Phase::Unlock { passphrase: String::new(), error: Some("That passphrase isn't right.".into()) };
                    } else {
                        self.phase = Phase::Failed(error);
                    }
                }
            }
        }
        // Desktop's typing timer: a typist whose "stopped" never arrives is
        // dropped 15 seconds after their last "started".
        self.typing.retain(|_, set| {
            set.retain(|_, since| since.elapsed() < TYPING_TIMEOUT);
            !set.is_empty()
        });
        while let Some(event) = self.events.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.diag.event(&event);
            self.on_event(event);
        }
        while let Ok(loaded) = self.loaded.try_recv() {
            self.diag.loaded();
            self.on_loaded(loaded);
        }
        let now = Instant::now();
        self.toasts.retain(|t| t.until > now);
        self.take_handoffs();
    }

    /// Later launches: each shows the window (Desktop's `second-instance`)
    /// and may bring a link; links open once the account is ready.
    fn take_handoffs(&mut self) {
        if let Some(token) = self.activate.take()
            && let Some(activator) = self.activator.as_mut()
        {
            activator.activate(token.as_deref());
        }
        let requests: Vec<_> = self.handoff.as_ref().map(|inbox| inbox.requests.try_iter().collect()).unwrap_or_default();
        for request in requests {
            let ctx = self.ctx.clone();
            self.show_window(&ctx);
            self.activate = Some(request.token);
            ctx.request_repaint();
            if request.url.is_some() {
                self.pending_link = request.url;
            }
        }
        if matches!(self.phase, Phase::Ready)
            && let Some(url) = self.pending_link.take()
        {
            crate::handoff::open(self, &url);
        }
    }

    fn attach(&mut self, backend: Backend, mut events: futures::channel::mpsc::UnboundedReceiver<Event>) {
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        std::thread::Builder::new()
            .name("langis-events".into())
            .spawn(move || {
                while let Some(event) = futures::executor::block_on(events.next()) {
                    if tx.send(event).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
            })
            .expect("the event thread");
        self.backend = Some(backend);
        self.events = Some(rx);
        self.load(|db| async move { Some(Loaded::Theme(db.setting(langis_core::SETTING_THEME).await.ok().flatten())) });
    }

    fn on_event(&mut self, event: Event) {
        if self.fun.on_event(&event) {
            return;
        }
        if crate::local_backups::on_event(self, &event) {
            return;
        }
        match event {
            Event::NeedsLinking => {
                self.phase = Phase::Linking { url: None, error: None, qr: None };
                self.send(Command::Link);
            }
            Event::LinkUrl(url) => {
                let qr = crate::startup::qr_texture(&self.ctx, url.as_str());
                self.phase = Phase::Linking { url: Some(url.to_string()), error: None, qr };
            }
            Event::Linked => self.phase = Phase::Syncing,
            Event::LinkedOtherAccount => {
                self.link_other_account = true;
                // Asked at a start, before any link screen.
                if !matches!(self.phase, Phase::Linking { .. }) {
                    self.phase = Phase::Linking { url: None, error: None, qr: None };
                }
            }
            Event::LinkFailed { error: kind, .. } => {
                if let Phase::Linking { error, .. } = &mut self.phase {
                    *error = Some(kind);
                }
            }
            Event::Ready { aci, phone } => {
                self.aci = aci;
                self.phone = phone;
                self.phase = Phase::Ready;
                self.reload_conversations();
                self.load_notify_prefs();
                self.load_me();
                self.load_reactions();
                self.load_link_previews();
                self.load_recent_emoji();
                self.load_badges();
                self.send(Command::LoadBackupMediaDownload);
                self.load(|db| async move {
                    let get = |v: Option<String>| v.map(|v| v == "true");
                    let auto_convert = get(db.setting(crate::settings::SETTING_AUTO_CONVERT_EMOJI).await.ok().flatten()).unwrap_or(true);
                    let formatting = get(db.setting(crate::settings::SETTING_TEXT_FORMATTING).await.ok().flatten()).unwrap_or(true);
                    let tone = db.setting(crate::settings::SETTING_SKIN_TONE).await.ok().flatten().and_then(|v| v.parse::<usize>().ok()).filter(|i| (1..=5).contains(i));
                    let skin_tone = tone.map(|i| langis_emoji::SkinTone::ALL[i - 1]);
                    let spell = get(db.setting(crate::spell::SETTING_SPELL_CHECK).await.ok().flatten()).unwrap_or(true);
                    let badge_chats = get(db.setting(crate::settings::SETTING_BADGE_CHATS).await.ok().flatten()).unwrap_or(false);
                    let tray_setting = get(db.setting(crate::settings::SETTING_TRAY).await.ok().flatten());
                    let hide_menu_bar = get(db.setting(crate::menu_bar::SETTING_HIDE_MENU_BAR).await.ok().flatten()).unwrap_or(false);
                    let tray_start = get(db.setting(crate::settings::SETTING_TRAY_START).await.ok().flatten()).unwrap_or(false);
                    let mic = get(db.setting(crate::permissions::SETTING_MIC).await.ok().flatten()).unwrap_or(false);
                    let camera = get(db.setting(crate::permissions::SETTING_CAMERA).await.ok().flatten()).unwrap_or(false);
                    let badge_muted = get(db.setting(crate::settings::SETTING_BADGE_MUTED).await.ok().flatten()).unwrap_or(true);
                    let words: Vec<String> = db.setting(crate::spell::SETTING_SPELL_WORDS).await.ok().flatten().and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default();
                    Some(Loaded::Apply(Box::new(move |app: &mut App| {
                        app.input = InputPrefs { auto_convert, formatting, skin_tone, spell };
                        app.badge_prefs = BadgePrefs { chats: badge_chats, muted: badge_muted };
                        // Desktop's Minimize to system tray defaults off; a
                        // stored choice turns it on. Without a StatusNotifier
                        // host it stays off, or closing would hide the window
                        // for good.
                        let tray = tray_setting.unwrap_or(false);
                        app.tray_prefs = (tray, tray_start);
                        // The demo has no real devices to guard.
                        app.media_perms = (mic || app.demo, camera || app.demo);
                        app.hide_menu_bar = hide_menu_bar;
                        let ctx = app.ctx.clone();
                        if !app.set_tray(&ctx, tray) {
                            // No StatusNotifier host, or the setting is off:
                            // keep closing as quitting.
                            app.tray_prefs.0 = false;
                        }
                        // Desktop's Start minimized to tray.
                        if app.tray_prefs.0 && tray_start {
                            app.hide_window(&ctx);
                        }
                        crate::emoji_picker::set_skin_tone(skin_tone);
                        crate::spell::start(&app.ctx, words);
                    })))
                });
                self.load(|db| async move {
                    let gifs = db.setting("ui.recent_gifs").await.ok().flatten().map(|s| crate::fun::parse_recent_gifs(&s)).unwrap_or_default();
                    let stickers = db.setting("ui.recent_stickers").await.ok().flatten().map(|s| crate::fun::parse_recent_stickers(&s)).unwrap_or_default();
                    Some(Loaded::Apply(Box::new(move |app: &mut App| {
                        app.fun.recent_gifs = gifs;
                        app.fun.recent_stickers = stickers;
                    })))
                });
                self.send(Command::LoadCallDevices);
                crate::panes::on_ready(self);
            }
            // Desktop keeps the window as it was and shows DialogRelink in
            // the left pane; relinking starts from its click.
            Event::Unlinked => self.unlinked = true,
            Event::Connection(state) => {
                self.connection = state;
                if self.connection == ConnectionState::Online
                    && let Some((conversation, message_id, mentions_me, replies_to_me)) = self.held_notify.take()
                {
                    self.notify_message(&conversation, message_id, mentions_me, replies_to_me);
                }
            }
            Event::History(progress) => self.history = Some(progress),
            Event::ConversationsChanged | Event::ContactsSynced | Event::ProfileChanged(_) => self.reload_conversations(),
            Event::AuthorNamesChanged(pairs) => self.names.extend(pairs),
            Event::Incoming { conversation, message_id, mentions_me, replies_to_me } => {
                self.notify_message(&conversation, message_id, mentions_me, replies_to_me);
                self.on_event(Event::MessageChanged { conversation, message_id });
            }
            Event::MessageChanged { conversation, message_id } => {
                if self.selected.as_ref() == Some(&conversation) {
                    self.next_read += 1;
                    let read = self.next_read;
                    self.message_reads.insert(message_id, read);
                    self.load(move |db| async move { db.message(message_id).await.ok().flatten().map(|m| Loaded::Message(m, read)) });
                    // Only while the newest messages are in view, as Desktop
                    // marks read what's been scrolled to.
                    if self.focused && self.chat.as_ref().is_none_or(|c| !c.scrolled_up) {
                        self.send(Command::MarkRead { conversation });
                    }
                }
            }
            Event::MessageRemoved { conversation, message_id } => {
                if let Some(chat) = self.chat.as_mut().filter(|c| c.id == conversation) {
                    chat.messages.retain(|m| m.id != message_id);
                }
            }
            Event::ConversationCleared(conversation) => {
                if self.selected.as_ref() == Some(&conversation) {
                    self.open(conversation);
                }
            }
            Event::ConversationRemoved(conversation) => {
                if self.selected.as_ref() == Some(&conversation) {
                    self.selected = None;
                    self.chat = None;
                }
                self.reload_conversations();
            }
            Event::Typing { conversation, author, started } => {
                let set = self.typing.entry(conversation).or_default();
                if started {
                    set.insert(author, Instant::now());
                } else {
                    set.remove(&author);
                }
            }
            Event::Call(update) => {
                // Desktop's presenting toasts: someone, or we, stopped.
                if let (Some(old), Some(new)) = (self.call.as_ref(), update.as_ref()) {
                    if old.sharing && !new.sharing {
                        self.panes.call_toasts.push((tr("You stopped presenting").into(), Instant::now()));
                    }
                    for p in old.participants.iter().filter(|p| p.presenting) {
                        if !new.participants.iter().any(|n| n.demux_id == p.demux_id && n.presenting) {
                            let name = self.name(&p.aci);
                            self.panes.call_toasts.push((crate::i18n::tf("icu:calling__presenting--person-stopped", &format!("{name} stopped presenting"), &[("name", crate::i18n::Arg::from(&name))]), Instant::now()));
                        }
                    }
                }
                if update.is_none() {
                    self.panes.call_toasts.clear();
                }
                // Ring while a call rings us; a notification when it starts.
                let ringing = update.as_ref().is_some_and(|u| u.incoming && u.status == langis_core::CallStatus::Ringing);
                // Desktop's `CallManager`: no ringtone or notification while
                // a notification profile that doesn't allow the call is on.
                let quiet = update.as_ref().is_some_and(|u| crate::notification_profiles::silenced(self, &u.conversation, true, false));
                let was_ringing = self.call.as_ref().is_some_and(|u| u.incoming && u.status == langis_core::CallStatus::Ringing);
                if ringing && !was_ringing {
                    self.call_view.ring_quiet = quiet;
                    if quiet {
                        tracing::info!("a notification profile keeps the incoming call out of sight");
                    }
                }
                if ringing && !was_ringing && !quiet {
                    if self.sound.ringtone {
                        crate::sounds::start_ring();
                    }
                    if self.sound.call_notify && self.notify.0 && !self.focused
                        && let Some(u) = update.as_ref()
                    {
                        // Desktop's incoming call notification plays TriTone.
                        if self.sound.notification {
                            crate::sounds::once(crate::sounds::Sound::TriTone);
                        }
                        // Desktop's `callingNotification`: no name when the
                        // content setting hides it.
                        let who = if self.notify.1 == "none" {
                            "langis".to_owned()
                        } else {
                            self.conversation(&u.conversation).map(|c| c.title.clone()).unwrap_or_else(|| "Someone".into())
                        };
                        let body = if u.video { tr("Incoming video call") } else { tr("Incoming voice call") };
                        let _ = self.loaded_tx.send(Loaded::Notify { title: who, body: body.into(), conversation: Some(u.conversation.clone()) });
                    }
                    if self.sound.attention {
                        self.ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Critical));
                    }
                } else if !ringing {
                    crate::sounds::stop_ring();
                }
                // Desktop's call tones (`callingTones`): the call ending,
                // a hand going up, someone starting to present.
                if let (Some(before), None) = (self.call.as_ref(), update.as_ref())
                    && !(before.incoming && before.status == langis_core::CallStatus::Ringing)
                {
                    crate::sounds::once(crate::sounds::Sound::HangUp);
                }
                if let (Some(before), Some(now)) = (self.call.as_ref(), update.as_ref()) {
                    let mine = now.local_demux_id;
                    if now.raised_hands.iter().any(|h| !before.raised_hands.contains(h) && Some(*h) != mine) {
                        crate::sounds::once(crate::sounds::Sound::HandRaised);
                    }
                    let presenting = |u: &langis_core::CallUpdate| u.remote_sharing || u.participants.iter().any(|p| p.presenting);
                    if presenting(now) && !presenting(before) {
                        crate::sounds::once(crate::sounds::Sound::Presenting);
                    }
                }
                if update.is_none() {
                    self.call_view = Default::default();
                } else if self.call.is_none() && self.share_available.is_none() {
                    // Learn whether Present can work, to show it or not.
                    self.send(Command::LoadShareSources);
                }
                self.call = update;
            }
            Event::CallDevices(devices) => self.call_devices = devices,
            Event::CameraFailed(why) => self.toast(format!("The camera stopped: {why}")),
            Event::ShareSources(result) => {
                self.share_available = Some(result.as_ref().is_ok_and(|s| !s.is_empty()));
                if !std::mem::take(&mut self.share_requested) {
                    return;
                }
                // On Linux the one source is the desktop portal, which shows
                // its own picker once sharing starts.
                match result {
                    Ok(sources) if sources.len() == 1 => {
                        self.send(Command::StartSharing { source: sources[0].id.clone() });
                    }
                    Ok(sources) if sources.is_empty() => self.toast("Screen sharing isn't available on this desktop."),
                    Ok(sources) => self.share_sources = Some(sources),
                    Err(why) => self.toast(format!("Can't share your screen: {why}")),
                }
            }
            Event::BadgesChanged => self.load_badges(),
            Event::OwnProfileChanged => self.load_me(),
            Event::AccountSettingsChanged => {
                self.settings.stale = true;
                self.load_notify_prefs();
                self.load_reactions();
                self.load_link_previews();
            }
            Event::ViewOnceOpened(opened) => self.open_view_once(opened),
            Event::MessageStickerPack { pack: Some((id, key)), .. } => {
                self.send(Command::PreviewStickerPack { id: id.clone(), key: key.clone() });
                self.fun.preview = Some((id, key, None));
            }
            Event::AttachmentUnavailable { message_id, index, permanent } => {
                if permanent {
                    self.unavailable.insert((message_id, index));
                }
            }
            Event::DownloadProgress { message_id, index, received, total } => {
                if received == 0 {
                    self.downloads.remove(&(message_id, index));
                } else {
                    self.downloads.insert((message_id, index), (received, total));
                }
            }
            Event::LinkPreview { url, preview } => {
                // The story composer's link, or the chat composer's.
                if let Some(c) = self.panes.stories.composer.as_mut()
                    && c.preview_for.as_deref() == Some(url.as_str())
                {
                    c.preview = preview.clone();
                }
                if let Some(chat) = self.chat.as_mut() {
                    chat.preview.arrived(&url, preview);
                }
            }
            Event::PinsChanged(conversation) => {
                if self.selected.as_ref() == Some(&conversation) {
                    self.load_pinned(conversation);
                }
            }
            // Desktop's unread reminder, as a notification when they're on;
            // langis asks again hourly until told it was shown.
            Event::UnreadReminder { conversation, reminder } => {
                let (on, content) = self.notify.clone();
                if let Some(chat) = self.conversation(&conversation).filter(|_| on) {
                    let name = |id: &str| self.names.get(id).cloned().unwrap_or_else(|| tr("Unknown contact").to_owned());
                    let (title, body) = crate::unread_reminders::content(&reminder, &chat.title, content != "none", name);
                    let _ = self.loaded_tx.send(Loaded::Notify { title, body, conversation: Some(conversation.clone()) });
                    self.send(Command::UnreadReminderShown { conversation });
                }
            }
            Event::BackupStatus(status) => self.backups.status = Some(status),
            Event::BackupMediaDownload(download) => self.backups.download = Some(download),
            Event::CallQualitySurvey(call) => crate::call_survey::open(&self.ctx, call),
            // Desktop's toasts after a submission.
            Event::CallQualitySurveySent(result) => match result {
                Ok(()) => self.toast(tr("Thanks for your feedback!")),
                Err(_) => self.toast(tr("Failed to submit survey")),
            },
            // Desktop's sticker pack toasts: hidden, with Undo; unhidden.
            Event::StickerPackHidden { id, key, hidden } => {
                if hidden {
                    self.toast_action(tr("Sticker pack hidden"), tr("Undo"), Command::SetStickerPackHidden { id, key, hidden: false });
                } else {
                    self.toast(tr("Sticker pack unhidden"));
                }
            }
            Event::Error(text) => {
                // A new group that failed: Desktop's error dialog instead.
                if self.panes.creating_group && text.contains("group") {
                    self.panes.creating_group = false;
                    self.panes.group_failed = true;
                } else {
                    self.toast(text);
                }
            }
            other => crate::panes::on_event(self, other),
        }
    }

    fn on_loaded(&mut self, loaded: Loaded) {
        match loaded {
            Loaded::Found(found) => self.on_found(found),
            Loaded::Conversations(list) => {
                // Names for group authors and mentions come with the list.
                for c in &list {
                    if c.kind == langis_store::ConversationKind::NoteToSelf {
                        continue;
                    }
                    if let Some(sid) = c.id.as_direct() {
                        self.names.insert(sid.to_owned(), c.title.clone());
                    }
                }
                // Read elsewhere, as on the phone: its notifications go too.
                for c in &list {
                    if c.unread_count == 0 && !c.marked_unread {
                        self.close_notifications(&c.id);
                    }
                }
                self.conversations = list;
            }
            Loaded::Messages { conversation, older, messages } => {
                if let Some(chat) = self.chat.as_mut().filter(|c| c.id == conversation) {
                    chat.take_page(messages, older);
                }
            }
            Loaded::Message(message, read) => {
                if self.message_reads.get(&message.id).is_some_and(|latest| *latest > read) {
                    return;
                }
                self.lightbox_update(&message);
                if let Some(chat) = self.chat.as_mut().filter(|c| c.id == message.conversation_id) {
                    chat.upsert(message);
                }
            }
            Loaded::Names(pairs) => self.names.extend(pairs),
            Loaded::Unverified { conversation, people, then } => {
                if people.is_empty() {
                    self.finish_send(then);
                } else {
                    let _ = conversation;
                    self.safety = Some(SafetyPrompt { people, then });
                }
            }
            Loaded::Settings(snapshot) => self.settings.snapshot = Some(*snapshot),
            Loaded::NotifyPrefs { on, content, nav_collapsed, sound } => {
                self.notify = (on, content);
                self.sound = sound;
                self.nav_collapsed = nav_collapsed;
            }
            Loaded::Me { name, photo } => {
                if let Some(name) = &name {
                    self.names.insert(self.aci.clone(), name.clone());
                }
                self.me = (name.unwrap_or_default(), photo);
            }
            Loaded::Notify { title, body, conversation } => {
                let (tx, ctx) = (self.loaded_tx.clone(), self.ctx.clone());
                let shown_notifications = self.shown_notifications.clone();
                std::thread::spawn(move || {
                    // A click on Desktop's notification brings the window
                    // up on the chat (the server's "default" action).
                    let shown = notify_rust::Notification::new().appname("langis").summary(&title).body(&escape_markup(&body)).action("default", "Open").show();
                    match shown {
                        Ok(handle) => {
                            let id = handle.id();
                            if let Some(c) = &conversation {
                                shown_notifications.lock().unwrap().entry(c.clone()).or_default().push(id);
                            }
                            let key = conversation.clone();
                            handle.wait_for_action(|action| {
                                if action != "default" {
                                    return;
                                }
                                let open = Loaded::Apply(Box::new(move |app: &mut App| {
                                    let ctx = app.ctx.clone();
                                    app.show_window(&ctx);
                                    if let Some(id) = conversation {
                                        app.tab = Tab::Chats;
                                        if app.selected.as_ref() != Some(&id) {
                                            app.open(id);
                                        }
                                    }
                                }));
                                let _ = tx.send(open);
                                ctx.request_repaint();
                            });
                            // Closed, clicked or dismissed: no longer ours to close.
                            if let Some(c) = key {
                                let mut shown = shown_notifications.lock().unwrap();
                                if let Some(ids) = shown.get_mut(&c) {
                                    ids.retain(|&i| i != id);
                                    if ids.is_empty() {
                                        shown.remove(&c);
                                    }
                                }
                            }
                        }
                        Err(error) => tracing::warn!(%error, "couldn't show a notification"),
                    }
                });
            }
            Loaded::Apply(apply) => apply(self),
            Loaded::Chat(crate::chat::ChatLoaded::Jump { conversation, message_id }) => self.open_at(conversation, message_id),
            Loaded::Chat(loaded) => {
                if let Some(chat) = self.chat.as_mut() {
                    chat.on_loaded(loaded);
                }
            }
            Loaded::Reactions(list) => self.reactions = list,
            Loaded::LinkPreviews(on) => self.link_previews = on,
            Loaded::Lightbox { conversation, message_id, index, items } => self.lightbox_loaded(conversation, message_id, index, items),
            Loaded::Theme(theme) => {
                self.theme = theme.unwrap_or_else(|| "system".into());
                self.apply_theme();
            }
        }
    }

    pub fn load_me(&self) {
        let aci = self.aci.clone();
        self.load(move |db| async move {
            let profile = langis_core::own_profile(&db, &aci).await;
            Some(Loaded::Me { name: profile.name(), photo: profile.photo.map(|p| p.to_string_lossy().into_owned()) })
        });
        // Desktop's username megaphone, until there's a username or it's
        // been answered.
        let aci = self.aci.clone();
        self.load(move |db| async move {
            let profile = langis_core::own_profile(&db, &aci).await;
            let answered = db.setting(crate::panes::SETTING_USERNAME_MEGAPHONE).await.ok().flatten().is_some();
            let show = profile.username.is_none() && !answered;
            let corrupted = (profile.username_corrupted, profile.username_link_corrupted);
            Some(Loaded::Apply(Box::new(move |app: &mut App| {
                app.panes.username_megaphone = show;
                app.panes.username_corrupted = corrupted;
            })))
        });
    }

    /// The reaction bar's emoji: the account's, with Desktop's defaults
    /// for any missing.
    pub fn load_reactions(&self) {
        self.load(|db| async move {
            let saved: Vec<String> = db
                .setting(langis_core::SETTING_PREFERRED_REACTIONS)
                .await
                .ok()
                .flatten()
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default();
            let list = crate::actions::DEFAULT_REACTIONS
                .iter()
                .enumerate()
                .map(|(i, d)| saved.get(i).filter(|e| !e.is_empty()).cloned().unwrap_or_else(|| d.to_string()))
                .collect();
            Some(Loaded::Reactions(list))
        });
    }

    /// Who shows which badge, and its downloaded images.
    pub fn load_badges(&self) {
        self.load(|db| async move {
            let holders = db.badge_holders().await.ok()?;
            let badges = db.badges().await.ok()?;
            let files = db.badge_image_files().await.ok()?;
            let mut out = std::collections::HashMap::new();
            for (sid, ids) in holders {
                let Some(badge) = ids.first().and_then(|id| badges.iter().find(|b| &b.id == id)) else { continue };
                // The second size fits a chat list avatar; else the first.
                let Some(image) = badge.images.get(1).or(badge.images.first()) else { continue };
                let path = |url: &Option<String>| url.as_ref().and_then(|u| files.get(u).cloned());
                let (light, dark) = (path(&image.light), path(&image.dark).or_else(|| path(&image.light)));
                if light.is_some() || dark.is_some() {
                    out.insert(sid, (light, dark));
                }
            }
            Some(Loaded::Apply(Box::new(move |app: &mut App| app.badges = out)))
        });
    }

    /// The badge image to draw on someone's avatar, for the theme.
    pub fn badge_for(&self, aci: &str) -> Option<&str> {
        let (light, dark) = self.badges.get(aci)?;
        let dark_theme = crate::theme::Palette::of(&self.ctx).dark;
        if dark_theme { dark.as_deref().or(light.as_deref()) } else { light.as_deref().or(dark.as_deref()) }
    }

    /// Desktop keeps the last 32 emoji used for its pickers' Recents.
    pub fn load_recent_emoji(&self) {
        self.load(|db| async move {
            let used: Vec<String> = db.emoji_usage().await.ok()?.into_iter().take(32).map(|u| u.emoji).collect();
            Some(Loaded::Apply(Box::new(move |app: &mut App| app.recent_emoji = used)))
        });
    }

    /// Notes an emoji was sent or reacted with, for Recents. The store
    /// keeps this for frontends to write (langis's frontend guide).
    pub fn use_emoji(&self, emoji: &str) {
        let emoji = emoji.to_owned();
        self.load(move |db| async move {
            db.record_emoji_use(&emoji).await.ok()?;
            let used: Vec<String> = db.emoji_usage().await.ok()?.into_iter().take(32).map(|u| u.emoji).collect();
            Some(Loaded::Apply(Box::new(move |app: &mut App| app.recent_emoji = used)))
        });
    }

    pub fn load_link_previews(&self) {
        self.load(|db| async move {
            let on = db.setting(langis_core::SETTING_LINK_PREVIEWS).await.ok().flatten().as_deref() != Some("false");
            Some(Loaded::LinkPreviews(on))
        });
    }

    pub fn load_pinned(&self, conversation: ConversationId) {
        self.load(move |db| async move {
            let messages = db.pinned_messages(&conversation).await.unwrap_or_default();
            Some(Loaded::Chat(crate::chat::ChatLoaded::Pinned { conversation, messages }))
        });
    }

    pub fn load_notify_prefs(&self) {
        self.load(|db| async move {
            let on = db.setting(crate::settings::SETTING_NOTIFICATIONS).await.ok().flatten().as_deref() != Some("false");
            let content = db.setting(crate::settings::SETTING_NOTIFICATION_CONTENT).await.ok().flatten().unwrap_or_else(|| "all".into());
            let nav_collapsed = db.setting(crate::settings::SETTING_NAV_TABS_COLLAPSED).await.ok().flatten().as_deref() == Some("true");
            let mut values: [Option<String>; 5] = Default::default();
            for (slot, key) in values.iter_mut().zip(crate::sounds::KEYS) {
                *slot = db.setting(key).await.ok().flatten();
            }
            let sound = crate::sounds::Prefs::from_values(values);
            Some(Loaded::NotifyPrefs { on, content, nav_collapsed, sound })
        });
        self.load(|db| async move {
            let mut account = langis_store::ChatNotify::default();
            for kind in langis_store::ChatNotifyKind::ALL {
                let setting = langis_core::AccountSetting::for_chat(kind);
                let on = setting.is_on(db.setting(setting.key()).await.ok().flatten().as_deref());
                match kind {
                    langis_store::ChatNotifyKind::Calls => account.calls = Some(on),
                    langis_store::ChatNotifyKind::Mentions => account.mentions = Some(on),
                    langis_store::ChatNotifyKind::Replies => account.replies = Some(on),
                    langis_store::ChatNotifyKind::UnreadReminders => account.unread_reminders = Some(on),
                }
            }
            Some(Loaded::Apply(Box::new(move |app: &mut App| app.account_notify = account)))
        });
    }

    /// Whether a chat's `kind` is on: its own setting, else the account's
    /// (Desktop's `getNotifyWhileMutedForConversation`).
    pub fn chat_notify_on(&self, chat: &langis_store::Conversation, kind: langis_store::ChatNotifyKind) -> bool {
        chat.notify.on(kind, |k| self.account_notify.get(k).unwrap_or(false))
    }

    /// A new message, as a desktop notification: not for the chat being
    /// read, and not for a muted chat unless it's a group and the message
    /// mentions or answers us while that kind is on there (Desktop's
    /// `maybeNotify`, `isAllowedByConversation`).
    fn notify_message(&mut self, conversation: &ConversationId, message_id: i64, mentions_me: bool, replies_to_me: bool) {
        let (on, content) = self.notify.clone();
        let Some(chat) = self.conversation(conversation) else { return };
        let reading = self.focused && self.selected.as_ref() == Some(conversation);
        let draining = self.connection != ConnectionState::Online;
        // Desktop's in-chat sound, for the chat being read.
        if reading && !draining && self.sound.in_chat && !chat.muted {
            crate::sounds::once(crate::sounds::Sound::Pop);
        }
        use langis_store::ChatNotifyKind as K;
        let allowed = !chat.muted
            || (chat.kind == langis_store::ConversationKind::Group
                && ((mentions_me && self.chat_notify_on(chat, K::Mentions)) || (replies_to_me && self.chat_notify_on(chat, K::Replies))));
        if !on || reading || !allowed {
            return;
        }
        // Desktop's `maybeNotify`: quiet while a notification profile that
        // doesn't allow this chat (or mentions, for one) is on.
        if crate::notification_profiles::silenced(self, conversation, false, mentions_me || replies_to_me) {
            return;
        }
        if draining {
            self.held_notify = Some((conversation.clone(), message_id, mentions_me, replies_to_me));
            return;
        }
        if self.sound.notification {
            crate::sounds::once(crate::sounds::Sound::Pop);
        }
        if self.sound.attention {
            self.ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational));
        }
        let (title, group) = (chat.title.clone(), chat.kind == langis_store::ConversationKind::Group);
        if content == "none" {
            let loaded = Loaded::Notify { title: "langis".into(), body: "New message".into(), conversation: Some(conversation.clone()) };
            let _ = self.loaded_tx.send(loaded);
            return;
        }
        let conversation = conversation.clone();
        self.load(move |db| async move {
            let message = db.message(message_id).await.ok().flatten()?;
            let mut body = if content == "name" {
                "New message".to_owned()
            } else if message.body.is_empty() {
                message.attachments.first().map(|a| langis_store::attachment_preview(a).to_owned()).unwrap_or_else(|| "New message".into())
            } else {
                // Spoilers stay hidden, as Desktop's notification text does.
                langis_store::hide_spoilers(&message.body, &message.styles)
            };
            if group && content == "all" && let Some(author) = &message.author_name {
                body = format!("{author}: {body}");
            }
            Some(Loaded::Notify { title, body, conversation: Some(conversation) })
        });
    }

    pub fn apply_theme(&self) {
        let preference = match self.theme.as_str() {
            "light" => egui::ThemePreference::Light,
            "dark" => egui::ThemePreference::Dark,
            _ => egui::ThemePreference::System,
        };
        self.ctx.set_theme(preference);
    }

    pub fn reload_conversations(&self) {
        self.load(|db| async move { db.conversations().await.ok().map(Loaded::Conversations) });
        // The @ badge: unread mentions in each chat with unread messages.
        let me = self.aci.clone();
        self.load(move |db| async move {
            let mut counts = std::collections::HashMap::new();
            for c in db.conversations().await.ok()?.into_iter().filter(|c| c.unread_count > 0) {
                let n = db.unread_mentions(&c.id, &me).await.map(|m| m.len()).unwrap_or(0);
                if n > 0 {
                    counts.insert(c.id, n as u32);
                }
            }
            Some(Loaded::Apply(Box::new(move |app: &mut App| app.unread_mentions = counts)))
        });
        // Calls are messages: whatever changes the chat list may change this.
        self.load(|db| async move {
            let n = db.unseen_calls().await.ok()?;
            Some(Loaded::Apply(Box::new(move |app: &mut App| app.unseen_calls = n.max(0) as u32)))
        });
    }

    /// Opens a chat: saves the draft of the one being left, loads the
    /// newest messages and marks it read.
    pub fn open(&mut self, id: ConversationId) {
        if let Some(chat) = self.chat.take() {
            chat.save_draft(self);
            if chat.typing_sent {
                self.send(Command::Typing { conversation: chat.id.clone(), started: false });
            }
        }
        let draft = self.conversation(&id).and_then(|c| c.draft.clone()).unwrap_or_default();
        let styles = self.conversation(&id).map(|c| c.draft_styles.clone()).unwrap_or_default();
        let mut chat = ChatView::new(id.clone(), draft.clone());
        chat.unread_at_open = self.conversation(&id).map(|c| c.unread_count).unwrap_or(0);
        chat.spans = crate::composer::Spans::new(&draft, styles, Vec::new());
        self.chat = Some(chat);
        self.selected = Some(id.clone());
        self.tab = Tab::Chats;
        let members: Vec<String> = self.conversation(&id).map(|c| c.members.clone()).unwrap_or_default();
        let page = id.clone();
        self.load(move |db| async move {
            db.messages(&page, None, crate::chat::PAGE).await.ok().map(|messages| Loaded::Messages { conversation: page, older: false, messages })
        });
        if !members.is_empty() {
            self.load(move |db| async move { db.display_names(&members).await.ok().map(Loaded::Names) });
        }
        self.load_pinned(id.clone());
        // Desktop's "Verified" under a 1:1's name.
        if let Some(sid) = id.as_direct().map(str::to_owned) {
            let chat_id = id.clone();
            self.load(move |db| async move {
                let verified = langis_core::contact_details(&db, &sid).await.verified;
                Some(Loaded::Apply(Box::new(move |app: &mut App| {
                    if let Some(chat) = app.chat.as_mut().filter(|c| c.id == chat_id) {
                        chat.verified = verified;
                    }
                })))
            });
        }
        // Whether its group has a call going, for the call notices' Join.
        if self.conversation(&id).is_some_and(|c| c.kind == langis_store::ConversationKind::Group) {
            self.send(Command::PeekGroupCall { conversation: id.clone() });
        }
        // Unread mentions are read before the chat is marked read, so its @
        // button has them.
        let me = self.aci.clone();
        self.load(move |db| async move {
            let mentions = db.unread_mentions(&id, &me).await.unwrap_or_default();
            Some(Loaded::Apply(Box::new(move |app: &mut App| {
                if let Some(chat) = app.chat.as_mut().filter(|c| c.id == id) {
                    chat.unread_mentions = mentions;
                }
                app.send(Command::MarkRead { conversation: id });
            })))
        });
    }

    /// Closes the open chat (Desktop's Ctrl+Shift+C), keeping its draft.
    pub fn close_chat(&mut self) {
        if let Some(chat) = self.chat.take() {
            chat.save_draft(self);
            if chat.typing_sent {
                self.send(Command::Typing { conversation: chat.id.clone(), started: false });
            }
        }
        self.selected = None;
        self.panes.details = None;
    }

    /// Opens a chat at one of its messages (a search result, a pin, a
    /// quote): the messages around it, scrolled to and flashed.
    pub fn open_at(&mut self, conversation: ConversationId, message_id: i64) {
        let loaded_here = self.chat.as_ref().is_some_and(|c| c.id == conversation && c.messages.iter().any(|m| m.id == message_id));
        if loaded_here {
            if let Some(chat) = self.chat.as_mut() {
                chat.scroll_target = Some(message_id);
            }
            return;
        }
        if self.selected.as_ref() != Some(&conversation) {
            self.open(conversation.clone());
        }
        let around = crate::chat::AROUND;
        self.load(move |db| async move {
            let messages = db.messages_around(&conversation, message_id, around, around).await.ok()?;
            Some(Loaded::Chat(crate::chat::ChatLoaded::Around { conversation, target: message_id, messages }))
        });
    }

    pub fn load_older(&mut self) {
        let Some(chat) = self.chat.as_mut() else { return };
        if chat.loading_older || chat.at_start {
            return;
        }
        let Some(oldest) = chat.messages.first().map(|m| m.id) else { return };
        chat.loading_older = true;
        let id = chat.id.clone();
        self.load(move |db| async move {
            db.messages(&id, Some(oldest), crate::chat::PAGE).await.ok().map(|messages| Loaded::Messages { conversation: id, older: true, messages })
        });
    }

    /// Sends after checking safety numbers, as Desktop does: anyone
    /// verified whose number changed holds the send until the user answers.
    pub fn send_checked(&self, conversation: ConversationId, then: PendingSend) {
        let Some(chat) = self.conversation(&conversation).cloned() else {
            self.finish_send(then);
            return;
        };
        let names = self.names.clone();
        self.load(move |db| async move {
            let unverified = langis_core::unverified_people(&db).await;
            let stopping = langis_core::stopping_send(&chat, &unverified);
            let people = stopping
                .into_iter()
                .map(|sid| {
                    let name = names.get(&sid).cloned().unwrap_or_else(|| chat.title.clone());
                    (sid, name)
                })
                .collect();
            Some(Loaded::Unverified { conversation, people, then })
        });
    }

    pub fn finish_send(&self, then: PendingSend) {
        match then {
            PendingSend::Command(command) => self.send(*command),
            PendingSend::Retry(message_id) => self.send(Command::RetrySend { message_id }),
        }
    }

    /// "Send anyway": accepts each new safety number, then sends.
    pub fn send_anyway(&mut self) {
        let Some(prompt) = self.safety.take() else { return };
        for (sid, _) in &prompt.people {
            self.send(Command::SetVerified { conversation: ConversationId::direct(sid), verified: false });
        }
        self.finish_send(prompt.then);
    }

    /// Desktop's consecutive playback: when a voice message ends, the
    /// next message plays if it's a voice message too.
    fn play_next_voice(&mut self, (conversation, message_id): (ConversationId, i64)) {
        let Some(chat) = self.chat.as_ref().filter(|c| c.id == conversation) else { return };
        let Some(at) = chat.messages.iter().position(|m| m.id == message_id) else { return };
        // Desktop's VoiceNoteEnd when a run of voice messages is over.
        let next_voice = chat.messages.get(at + 1).filter(|n| n.attachments.iter().any(|a| a.voice));
        if next_voice.is_none() && chat.messages[at].attachments.iter().any(|a| a.voice) {
            crate::sounds::once(crate::sounds::Sound::VoiceNoteEnd);
        }
        let Some(next) = next_voice else { return };
        let Some(voice) = next.attachments.iter().find(|a| a.voice) else { return };
        let Some(path) = voice.local_path.clone() else { return };
        let Some(peaks) = self.audio.peaks(&self.ctx, &path) else { return };
        let (next_id, incoming) = (next.id, next.direction == langis_store::Direction::Incoming);
        let title = if incoming { next.author.as_deref().map(|a| self.name(a)).unwrap_or_default() } else { tr("You").to_owned() };
        self.audio.toggle(next_id, &conversation, title, &path, peaks.duration, None);
        if incoming {
            self.send(Command::MarkViewed { message_id: next_id });
        }
    }

    pub fn shutdown(&mut self) {
        self.audio.stop();
        if let Some(chat) = self.chat.take() {
            chat.save_draft(self);
        }
        if let Some(backend) = self.backend.take() {
            backend.stop(Duration::from_secs(5));
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Photos not drawn for 30 seconds are let go.
        if self.last_evict.elapsed() > Duration::from_secs(5) {
            self.last_evict = Instant::now();
            self.thumbs.evict(ctx, Duration::from_secs(30));
        }
        if let Some(finished) = self.audio.tick(ctx) {
            self.play_next_voice(finished);
        }
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        // Desktop refreshes the remote config when the window becomes active
        // (`maybeRefreshRemoteConfig`; langis waits two hours between).
        if focused && !self.focused && self.backend.is_some() {
            self.send(Command::RefreshRemoteConfig);
            // Back in the window with the open chat at its newest: what came
            // meanwhile is read now, as Desktop marks read on focus.
            if let Some(chat) = self.chat.as_ref().filter(|c| !c.scrolled_up)
                && let Some(c) = self.conversation(&chat.id)
                && (c.unread_count > 0 || c.marked_unread)
                && matches!(self.tab, Tab::Chats)
            {
                self.send(Command::MarkRead { conversation: chat.id.clone() });
            }
        }
        self.focused = focused;
        // The app redraws at least every 30 seconds; a much longer gap on
        // the wall clock means the machine slept. Desktop checks its
        // connections on resume (`powerMonitorResume`).
        let now = std::time::SystemTime::now();
        if let Some(last) = self.last_tick
            && now.duration_since(last).is_ok_and(|gap| gap > Duration::from_secs(90))
            && self.backend.is_some()
        {
            self.send(Command::Resumed);
        }
        self.last_tick = Some(now);
        // Desktop's `requestCloseConfirmation`: closing during a call asks
        // first.
        let closing = self.closing.load(std::sync::atomic::Ordering::Relaxed);
        if ctx.input(|i| i.viewport().close_requested()) && !closing && self.in_call() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.confirm_close = true;
        }
        self.poll();
        self.diag.frame(ctx);
        let key = egui::Id::unique("window-state");
        let mut window = ctx.data(|d| d.get_temp::<Option<crate::window_state::WindowState>>(key)).flatten();
        crate::window_state::track(&mut window, ctx);
        ctx.data_mut(|d| d.insert_temp(key, window));
        // The tray icon keeps working while the window is minimized or
        // hidden (no paint pass runs then): Open window and Quit, the
        // unread count, and closing to the tray.
        self.update_title(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.thumbs.begin_frame();
        crate::interaction::begin(self, ui.ctx());
        crate::view::show(self, ui);
        crate::interaction::end(self, ui.ctx());
        crate::notification_profiles::tick(self);
        crate::call::ring_follows_profile(self);
    }

    /// Touchpad scrolling as Chromium's (`scroll.rs`). `LANGIS_SCROLL_SPEED`
    /// overrides the 2.5 times speed.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        static SPEED: std::sync::LazyLock<f32> = std::sync::LazyLock::new(|| {
            std::env::var("LANGIS_SCROLL_SPEED").ok().and_then(|v| v.parse().ok()).filter(|v: &f32| *v > 0.).unwrap_or(2.5)
        });
        crate::interaction::inject(ctx, raw_input);
        self.momentum.apply(raw_input, *SPEED);
        if self.momentum.flinging() {
            ctx.request_repaint();
        }
    }

    fn on_exit(&mut self) {
        // The window's state for next time, as Desktop keeps it.
        if !self.demo
            && let Some(Some(window)) = self.ctx.data(|d| d.get_temp::<Option<crate::window_state::WindowState>>(egui::Id::unique("window-state")))
        {
            crate::window_state::save(&self.data_dir, &window);
        }
        if let Some(t) = self.tray.take() {
            t.stop();
        }
        self.shutdown();
        if let Some(drops) = &self.drops {
            drops.stop();
        }
        crate::video::clear_posters();
    }
}

impl App {
    /// In a call, or calling out (not just rung).
    pub fn in_call(&self) -> bool {
        self.call.as_ref().is_some_and(|c| c.status != langis_core::CallStatus::Ringing)
    }

    /// Desktop's in-call close confirmation; Close ends the call and quits.
    pub fn close_dialog(&mut self, ctx: &egui::Context) {
        use crate::dialog::{self, Answer, Variant};
        if !self.confirm_close {
            return;
        }
        let answer = dialog::show(ctx, egui::Id::unique("close-during-call"), "Close langis and end the call?", "", Some(tr("Not now")), &[(tr("Close"), Variant::StrongDestructive)]);
        match answer {
            Some(Answer::Action(_)) => {
                self.confirm_close = false;
                self.closing.store(true, std::sync::atomic::Ordering::Relaxed);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Some(Answer::Cancel) => self.confirm_close = false,
            None => {}
        }
    }
}

/// SIGTERM, SIGINT and SIGHUP close the window, so the app stops as on
/// a click of close: the backend hangs up a call and closes its databases.
/// A second signal exits at once.
fn quit_on_signals(ctx: &egui::Context) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    use std::sync::atomic::Ordering;
    let closing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT, signal_hook::consts::SIGHUP]);
    match signals {
        Ok(mut signals) => {
            let (ctx, flag) = (ctx.clone(), closing.clone());
            let _ = std::thread::Builder::new().name("langis-signals".into()).spawn(move || {
                for signal in signals.forever() {
                    if flag.swap(true, Ordering::Relaxed) {
                        std::process::exit(128 + signal);
                    }
                    tracing::info!(signal, "closing on a signal");
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    ctx.request_repaint();
                }
            });
        }
        Err(error) => tracing::warn!(%error, "can't listen for signals"),
    }
    closing
}

pub fn default_data_dir() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("langis-gui")
}

/// What the phone's Linked devices list shows.
pub fn device_name() -> String {
    let host = std::fs::read_to_string("/etc/hostname").ok().map(|h| h.trim().to_owned()).filter(|h| !h.is_empty());
    match host {
        Some(host) => format!("langis on {host}"),
        None => "langis".into(),
    }
}

/// Desktop clears a typing indicator 15 seconds after it last heard "started".
const TYPING_TIMEOUT: Duration = Duration::from_secs(15);
const ALREADY_RUNNING: &str = "langis-gui is already running for this account. Switch to its window (or close it first).";

/// Whether another running copy holds the data directory (the backend's
/// `langis.lock`). Checked up front so a passphrase isn't asked for first;
/// `Backend::start` still has the final say.
/// Demo scratch directories left behind (a run killed, or the screenshot
/// tests, which don't drop the app): removed once over ten minutes old and
/// not held by a running app, so /tmp (often a small RAM disk) doesn't fill.
fn sweep_demo_dirs() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let stale = entry.file_name().to_string_lossy().starts_with("langis-gui-demo-")
            && entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() > 600);
        if stale && !in_use(&path) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

fn in_use(dir: &std::path::Path) -> bool {
    let Ok(file) = std::fs::File::open(dir.join("langis.lock")) else { return false };
    matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// Notification servers that render body markup would draw a sender's
/// `<a href>` or `<img>`; escaped, it shows as typed.
fn escape_markup(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}
