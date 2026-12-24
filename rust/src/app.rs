//! Application controller: wires accounts, mount, sync, tray, window and IPC together.
//! Everything here runs on the UI thread; slow work goes through `background`.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

use crate::icons::Badge;
use crate::mount::{MountManager, Phase};
use crate::rclone::{self, Account, Quota};
use crate::settings::{self, Computer, Settings, Shared, SyncPair};
use crate::signin::{self, Details, Progress, SignIn};
use crate::sync::{self, Request, State, SyncManager};
use crate::changes::ChangeWatcher;
use crate::thumbs::Thumbnailer;
use crate::tray::{Action, Tray, TrayState};
use crate::ui::{AppWindow, FolderRow, Tone};
use crate::util::{self, lock};
use crate::{ipc, paths, Activity, Event, Sink, APP_ID, APP_NAME};

const CLIENT_HELP: &str = "https://rclone.org/drive/#making-your-own-client-id";
const ACTIVITY_LIMIT: usize = 300;

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// Run on the UI thread, from any thread.
fn on_ui(f: impl FnOnce(&Rc<App>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        let app = APP.with(|a| a.borrow().clone());
        if let Some(app) = app {
            f(&app);
        }
    });
}

/// Run `work` on its own thread, then `then` with the result on the UI thread.
fn background<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static, then: impl FnOnce(&Rc<App>, T) + Send + 'static) {
    std::thread::spawn(move || {
        let result = work();
        on_ui(move |app| then(app, result));
    });
}

type Answer = Box<dyn FnOnce(&Rc<App>)>;

pub struct App {
    pub window: AppWindow,
    pub settings: Shared,
    pub mount: MountManager,
    pub sync: SyncManager,
    thumbs: Thumbnailer,
    _changes: ChangeWatcher,
    tray: RefCell<Option<ksni::blocking::Handle<Tray>>>,
    tray_state: RefCell<Option<TrayState>>,
    clipboard: RefCell<Option<arboard::Clipboard>>,
    signin: RefCell<Option<SignIn>>,
    renewing: Cell<bool>,
    link: RefCell<String>,
    accounts: RefCell<Vec<Account>>,
    activity: Rc<VecModel<SharedString>>,
    transferring: Cell<bool>,
    last_error: RefCell<String>,
    told_background: Cell<bool>,
    quitting: Cell<bool>,
    answer: RefCell<Option<Answer>>,
    quota_timer: Timer,
}

impl App {
    /// Build the app and make it the target of UI-thread callbacks.
    pub fn start(settings: Settings, with_tray: bool) -> anyhow::Result<Rc<Self>> {
        let settings: Shared = Arc::new(Mutex::new(settings));
        let sink: Sink = Arc::new(|event| on_ui(move |app| app.event(event)));
        let sync = SyncManager::new(settings.clone(), sink.clone());
        let app = Rc::new(Self {
            window: AppWindow::new()?,
            mount: MountManager::new(settings.clone(), sink),
            _changes: ChangeWatcher::new(settings.clone(), sync.clone()),
            sync,
            thumbs: Thumbnailer::new(settings.clone()),
            settings,
            tray: RefCell::default(),
            tray_state: RefCell::default(),
            clipboard: RefCell::default(),
            signin: RefCell::default(),
            renewing: Cell::default(),
            link: RefCell::default(),
            accounts: RefCell::default(),
            activity: Rc::default(),
            transferring: Cell::default(),
            last_error: RefCell::default(),
            told_background: Cell::default(),
            quitting: Cell::default(),
            answer: RefCell::default(),
            quota_timer: Timer::default(),
        });
        APP.with(|a| *a.borrow_mut() = Some(app.clone()));
        app.fill_settings();
        app.connect();
        if with_tray {
            app.start_tray();
        }
        app.load_account();
        Ok(app)
    }

    fn config(&self) -> Settings {
        lock(&self.settings).clone()
    }

    fn connect(self: &Rc<Self>) {
        // The window lives in the App, so its callbacks hold only a weak reference.
        macro_rules! on {
            ($setter:ident, |$app:ident $(, $arg:ident)*| $body:expr) => {{
                let weak = Rc::downgrade(self);
                self.window.$setter(move |$($arg),*| {
                    if let Some($app) = weak.upgrade() { $body; }
                });
            }};
        }
        on!(on_account_selected, |a| a.show_account_note());
        on!(on_use_account, |a| {
            let index = a.window.get_account_index().max(0) as usize;
            let name = a.accounts.borrow().get(index).map(|x| x.name.clone());
            if let Some(name) = name {
                a.use_account(&name, false);
            }
        });
        on!(on_sign_in, |a| a.sign_in());
        on!(on_cancel_sign_in, |a| {
            a.signin.take();
            a.window.set_signing_in(false);
            a.window.set_sign_in_status("Sign-in cancelled.".into());
        });
        on!(on_open_sign_in_link, |a| util::open(&a.link.borrow()));
        on!(on_open_client_help, |_a| util::open(CLIENT_HELP));
        on!(on_open_folder, |a| a.open_folder());
        on!(on_open_web, |_a| util::open("https://drive.google.com"));
        on!(on_retry, |a| a.mount.restart());
        on!(on_add_folder, |a| a.begin_add());
        on!(on_sync_now, |a| a.sync.sync_all(true));
        on!(on_toggle_pause, |a| a.toggle_pause());
        on!(on_remove_folder, |a, id| a.remove_folder(&id));
        on!(on_folder_keep, |a, id| a.sync.request(&id, Request { resync: true, ..Default::default() }));
        on!(on_folder_delete, |a, id| a.confirm_delete(&id));
        on!(on_add_browse, |_a| pick_folder("Folder to sync", |app, path| {
            app.window.set_add_local(path.into());
            app.validate_add();
        }));
        on!(on_add_enter, |a, name| {
            let base = a.window.get_add_remote();
            a.browse_remote(if base.is_empty() { name.to_string() } else { format!("{base}/{name}") });
        });
        on!(on_add_up, |a| {
            let base = a.window.get_add_remote();
            a.browse_remote(base.rsplit_once('/').map_or(String::new(), |(up, _)| up.to_string()));
        });
        on!(on_add_place_changed, |a| a.browse_remote(String::new()));
        on!(on_add_changed, |a| a.validate_add());
        on!(on_add_confirm, |a| a.confirm_add());
        on!(on_sign_in_again, |a| a.renew());
        on!(on_disconnect_account, |a| a.disconnect());
        on!(on_choose_mountpoint, |_a| pick_folder("Choose an empty folder", |app, path| {
            app.window.set_mountpoint(path.into());
            app.window.set_mount_dirty(true);
        }));
        on!(on_apply_mount, |a| {
            let w = &a.window;
            settings::update(&a.settings, |s| {
                s.mountpoint = w.get_mountpoint().into();
                s.cache_size_gb = w.get_cache_gb().max(1) as u32;
                s.show_shared_with_me = w.get_show_shared();
                s.show_shared_drives = w.get_show_drives();
                s.thumbnails = w.get_thumbnails();
            });
            a.thumbs.set_enabled(w.get_thumbnails());
            w.set_mount_dirty(false);
            a.mount.restart();
        });
        on!(on_add_computer, |a| a.add_computer());
        on!(on_remove_computer, |a, name| a.remove_computer(&name));
        on!(on_limits_changed, |a| {
            settings::update(&a.settings, |s| {
                s.upload_limit_mb = f64::from(a.window.get_up_limit()) / 1024.0;
                s.download_limit_mb = f64::from(a.window.get_down_limit()) / 1024.0;
            });
            a.mount.apply_bwlimit();
        });
        on!(on_interval_changed, |a| {
            settings::update(&a.settings, |s| s.sync_interval_min = a.window.get_interval().max(1) as u64);
            a.sync.reload();
        });
        on!(on_autostart_changed, |a| if let Err(e) = set_autostart(a.window.get_autostart()) {
            a.window.set_autostart(paths::autostart_file().exists());
            a.notify("Can't change autostart", &e.to_string());
        });
        on!(on_notifications_changed, |a| {
            settings::update(&a.settings, |s| s.notifications = a.window.get_notifications())
        });
        on!(on_ask_answer, |a, yes| {
            a.window.set_asking(false);
            let answer = a.answer.take();
            if let (true, Some(answer)) = (yes, answer) {
                answer(&a);
            }
        });
        let weak = Rc::downgrade(self);
        self.window.window().on_close_requested(move || {
            if let Some(app) = weak.upgrade() {
                app.hidden();
            }
            slint::CloseRequestResponse::HideWindow
        });
        self.window.set_activity(ModelRc::from(self.activity.clone()));
    }

    fn fill_settings(&self) {
        let (w, s) = (&self.window, self.config());
        w.set_mountpoint(s.mountpoint.into());
        w.set_cache_gb(s.cache_size_gb as i32);
        w.set_show_shared(s.show_shared_with_me);
        w.set_show_drives(s.show_shared_drives);
        w.set_up_limit((s.upload_limit_mb * 1024.0).round() as i32);
        w.set_down_limit((s.download_limit_mb * 1024.0).round() as i32);
        w.set_interval(s.sync_interval_min as i32);
        w.set_notifications(s.notifications);
        w.set_thumbnails(s.thumbnails);
        w.set_autostart(paths::autostart_file().exists());
        w.set_mount_dirty(false);
    }

    pub fn present(&self) {
        if let Err(e) = self.window.show() {
            log::error!("showing window: {e}");
        }
        self.window.window().set_minimized(false);
    }

    /// Ask before doing something; `then` runs only after a yes.
    fn ask(&self, title: &str, text: &str, yes: &str, then: impl FnOnce(&Rc<App>) + 'static) {
        *self.answer.borrow_mut() = Some(Box::new(then));
        self.window.set_ask_title(title.into());
        self.window.set_ask_text(text.into());
        self.window.set_ask_yes(yes.into());
        self.window.set_asking(true);
        self.present();
    }

    pub fn notify(&self, title: &str, text: &str) {
        if !lock(&self.settings).notifications {
            return;
        }
        let mut n = notify_rust::Notification::new();
        // The body may contain file names, but servers interpret it as markup.
        let body = text.replace('&', "&amp;").replace('<', "&lt;");
        n.appname(APP_NAME).icon(APP_ID).summary(title).body(&body)
            .hint(notify_rust::Hint::DesktopEntry(APP_ID.into()));
        std::thread::spawn(move || {
            if let Err(e) = n.show() {
                log::warn!("notification: {e}");
            }
        });
    }

    fn hidden(&self) {
        if !self.told_background.replace(true) && !self.quitting.get() {
            self.notify(APP_NAME, "Still running in the background. Use the tray icon, or open the app again, to come back.");
        }
    }

    // --- tray ---

    fn start_tray(self: &Rc<Self>) {
        use ksni::blocking::TrayMethods;
        let tray = Tray {
            state: self.current_tray_state(),
            act: Box::new(|action| on_ui(move |app| app.tray_action(action))),
        };
        // Without a tray host (e.g. plain GNOME) the icon appears once one shows up.
        match tray.assume_sni_available(true).spawn() {
            Ok(handle) => *self.tray.borrow_mut() = Some(handle),
            Err(e) => log::warn!("no tray icon: {e}"),
        }
    }

    fn tray_action(self: &Rc<Self>, action: Action) {
        match action {
            Action::Toggle if self.window.window().is_visible() => {
                let _ = self.window.hide();
            }
            Action::Toggle | Action::Show => self.present(),
            Action::OpenFolder => self.open_folder(),
            Action::SyncNow => self.sync.sync_all(true),
            Action::TogglePause => self.toggle_pause(),
            Action::Quit => self.quit(true),
        }
    }

    pub fn current_tray_state(&self) -> TrayState {
        let (status, folders, s) = (self.mount.status(), self.sync.views(), self.config());
        let any = |test: fn(State) -> bool| folders.iter().any(|f| test(f.state));
        let (badge, text) = if s.account.is_empty() {
            (Badge::Paused, "Not signed in")
        } else if status.phase == Phase::Error {
            (Badge::Error, status.message.as_str())
        } else if any(|s| s.needs_attention() || s == State::Error) {
            (Badge::Error, "A synced folder needs attention")
        } else if matches!(status.phase, Phase::Starting | Phase::Stopping) {
            (Badge::Busy, status.message.as_str())
        } else if self.transferring.get() || any(|s| s == State::Syncing) {
            (Badge::Busy, "Syncing…")
        } else if s.sync_paused && !folders.is_empty() {
            (Badge::Paused, "Folder sync is paused")
        } else if status.phase == Phase::Mounted {
            (Badge::Ok, "Up to date")
        } else {
            (Badge::Paused, "Disconnected")
        };
        let text = if text.chars().count() > 70 { text.chars().take(67).chain("…".chars()).collect() } else { text.into() };
        TrayState { badge, text, mounted: status.phase == Phase::Mounted, has_folders: !folders.is_empty(), paused: s.sync_paused }
    }

    fn refresh_tray(&self) {
        let state = self.current_tray_state();
        if self.tray_state.borrow().as_ref() == Some(&state) {
            return;
        }
        *self.tray_state.borrow_mut() = Some(state.clone());
        if let Some(tray) = &*self.tray.borrow() {
            tray.update(move |t| t.state = state);
        }
    }

    // --- account ---

    fn load_account(self: &Rc<Self>) {
        self.show_computers();
        let account = self.config().account;
        let signed_in = !account.is_empty();
        self.window.set_signed_in(signed_in);
        self.window.set_account_label(account.into());
        self.show_mount();
        self.sync.reload();
        self.refresh_tray();
        if signed_in {
            self.mount.start();
            self.load_quota();
            self.quota_timer.start(TimerMode::Repeated, Duration::from_secs(600), || on_ui(|a| a.load_quota()));
            self.sync.sync_all(false);
        } else {
            self.quota_timer.stop();
            background(rclone::accounts, |app, result| match result {
                Ok(accounts) => {
                    let names: Vec<SharedString> = accounts.iter().map(|a| a.name.as_str().into()).collect();
                    *app.accounts.borrow_mut() = accounts;
                    app.window.set_accounts(ModelRc::new(VecModel::from(names)));
                    app.window.set_account_index(0);
                    app.show_account_note();
                }
                Err(e) => app.window.set_sign_in_status(e.to_string().into()),
            });
        }
    }

    fn show_account_note(&self) {
        let index = self.window.get_account_index().max(0) as usize;
        let shared = self.accounts.borrow().get(index).is_some_and(|a| !a.has_client_id);
        self.window.set_account_note(if shared {
            "This account uses rclone's shared Google client, which is being retired during 2026. If it stops \
             connecting, sign in below with your own client ID.".into()
        } else {
            SharedString::new()
        });
    }

    pub fn use_account(self: &Rc<Self>, name: &str, created: bool) {
        settings::update(&self.settings, |s| {
            s.account = name.into();
            s.account_created_by_app = created;
        });
        self.load_account();
    }

    fn load_quota(&self) {
        let account = self.config().account;
        let asked = account.clone();
        background(move || rclone::about(&account), move |app, result| match result {
            Ok(quota) if app.config().account == asked => app.show_quota(&quota),
            Ok(_) => {}
            Err(e) => log::info!("quota: {e}"),
        });
    }

    fn show_quota(&self, q: &Quota) {
        let Some(used) = q.used else { return };
        let mut text = match q.total {
            Some(total) if total > 0.0 => {
                self.window.set_storage_fraction((used / total).clamp(0.0, 1.0) as f32);
                format!("{} of {} used", util::human_size(used), util::human_size(total))
            }
            _ => {
                self.window.set_storage_fraction(-1.0);
                format!("{} used", util::human_size(used))
            }
        };
        if let Some(trashed) = q.trashed.filter(|t| *t > 0.0) {
            text += &format!(" · {} in trash", util::human_size(trashed));
        }
        self.window.set_storage_text(text.into());
    }

    fn sign_in(self: &Rc<Self>) {
        let w = &self.window;
        let field = |s: SharedString| s.trim().to_string();
        let details = Details {
            name: field(w.get_new_name()),
            client_id: field(w.get_client_id()),
            client_secret: field(w.get_client_secret()),
            renew: false,
        };
        if !signin::valid_name(&details.name) {
            w.set_sign_in_status("Account names can use letters, digits, “-” and “_”.".into());
        } else if details.client_id.is_empty() != details.client_secret.is_empty() {
            w.set_sign_in_status("Enter both the client ID and the client secret, or neither.".into());
        } else {
            self.renewing.set(false);
            w.set_signing_in(true);
            w.set_sign_in_link(false);
            w.set_sign_in_status("Continue in your browser…".into());
            self.run_sign_in(details);
        }
    }

    fn renew(self: &Rc<Self>) {
        self.renewing.set(true);
        self.window.set_account_label("Continue in your browser…".into());
        self.run_sign_in(Details { name: self.config().account, renew: true, ..Default::default() });
    }

    fn run_sign_in(self: &Rc<Self>, details: Details) {
        self.signin.take(); // cancels an earlier attempt and frees its port
        match SignIn::start(details, |p| on_ui(move |app| app.sign_in_progress(p))) {
            Ok(running) => *self.signin.borrow_mut() = Some(running),
            Err(e) => self.sign_in_progress(Progress::Done(Err(e.to_string()))),
        }
    }

    fn sign_in_progress(self: &Rc<Self>, progress: Progress) {
        let result = match progress {
            Progress::Link(link) => {
                *self.link.borrow_mut() = link;
                self.window.set_sign_in_link(true);
                return;
            }
            Progress::Done(result) => result,
        };
        self.signin.take();
        if self.renewing.replace(false) {
            self.window.set_account_label(self.config().account.into());
            match result {
                Ok(_) => {
                    self.mount.restart();
                    self.load_quota();
                }
                Err(e) => self.ask("Sign-in failed", &e, "Try again", |app| app.renew()),
            }
            return;
        }
        self.window.set_signing_in(false);
        match result {
            Ok(name) => {
                self.window.set_sign_in_status(SharedString::new());
                self.window.set_client_secret(SharedString::new());
                self.use_account(&name, true);
            }
            Err(e) => self.window.set_sign_in_status(e.into()),
        }
    }

    fn disconnect(&self) {
        let s = self.config();
        let account = s.account;
        let mut text = String::from("The Drive folder will be disconnected and folder sync will stop. No files are deleted.\n\n");
        text += &if s.account_created_by_app {
            "The saved Google sign-in will be removed from this computer.".to_string()
        } else {
            format!("The rclone account “{account}” stays available to rclone.")
        };
        let pending = self.mount.status().pending_uploads;
        if pending > 0 {
            text += &format!("\n\n{pending} file(s) are still waiting to upload. They stay in the cache and only upload if you connect “{account}” again.");
        }
        self.ask("Disconnect account?", &text, "Disconnect", move |app| {
            app.signin.take();
            app.renewing.set(false);
            let created = s.account_created_by_app;
            // Clearing the account first keeps anything from restarting the mount.
            settings::update(&app.settings, |s| {
                s.account.clear();
                s.account_created_by_app = false;
                s.upstreams.clear();
            });
            app.sync.reload();
            let mount = app.mount.clone();
            background(
                move || {
                    mount.stop();
                    let helper = rclone::delete_remote(&rclone::mount_remote(&account));
                    if created { helper.and(rclone::delete_remote(&account)) } else { helper }
                },
                |app, result| {
                    if let Err(e) = result {
                        log::warn!("removing account: {e}");
                    }
                    app.load_account();
                },
            );
        });
    }

    // --- computers ---

    fn show_computers(&self) {
        let names: Vec<SharedString> = self.config().account_computers().iter().map(|(_, n)| n.into()).collect();
        self.window.set_computers(ModelRc::new(VecModel::from(names)));
    }

    fn add_computer(&self) {
        let (w, s) = (&self.window, self.config());
        let name = w.get_computer_name().trim().to_string();
        let existing = s.account_computers();
        let problem = match rclone::folder_id(&w.get_computer_link()) {
            _ if name.is_empty() => Err("Enter a name for this computer."),
            _ if name.contains(['/', '=', '"']) || name == "." || name == ".." => {
                Err("The name can't contain “/”, “=” or quotes.")
            }
            _ if name == rclone::MY_DRIVE || name == rclone::SHARED_WITH_ME || s.upstreams.contains_key(&name)
                || existing.iter().any(|(_, n)| *n == name) => Err("That name is already used in your Drive folder."),
            None => Err("That isn't a Drive folder link. It should look like https://drive.google.com/drive/folders/…"),
            Some(id) if existing.iter().any(|(i, _)| *i == id) => Err("That computer is already added."),
            Some(id) => Ok(id),
        };
        let folder_id = match problem {
            Ok(id) => id,
            Err(text) => return w.set_computer_status(text.into()),
        };
        w.set_computer_busy(true);
        w.set_computer_status("Checking with Google Drive…".into());
        let computer = Computer { remote: s.account, name, folder_id };
        let (account, id) = (computer.remote.clone(), computer.folder_id.clone());
        background(move || rclone::check_folder(&account, &id), move |app, result| {
            let w = &app.window;
            w.set_computer_busy(false);
            if app.config().account != computer.remote {
                return w.set_computer_status(SharedString::new()); // account changed meanwhile
            }
            if let Err(e) = result {
                return w.set_computer_status(format!("Can't open that folder: {e}").into());
            }
            w.set_computer_status(format!("“{}” added.", computer.name).into());
            w.set_computer_name(SharedString::new());
            w.set_computer_link(SharedString::new());
            settings::update(&app.settings, |s| s.computers.push(computer));
            app.show_computers();
            app.mount.restart();
        });
    }

    fn remove_computer(&self, name: &str) {
        // Uploads are cached by section, so they would be stuck once it is gone.
        if self.mount.status().pending_uploads > 0 {
            return self.window.set_computer_status("Wait until all uploads are finished, then remove it.".into());
        }
        let name = name.to_string();
        let text = format!("“{name}” will no longer show up in your Drive folder. Nothing is deleted from Google Drive.");
        self.ask("Remove this computer?", &text, "Remove", move |app| {
            settings::update(&app.settings, |s| {
                let account = s.account.clone();
                s.computers.retain(|c| c.remote != account || c.name != name);
            });
            app.window.set_computer_status(SharedString::new());
            app.show_computers();
            app.mount.restart();
        });
    }

    // --- synced folders ---

    fn toggle_pause(&self) {
        let paused = lock(&self.settings).sync_paused;
        self.sync.set_paused(!paused);
    }

    fn show_folders(&self) {
        let paused = lock(&self.settings).sync_paused;
        self.window.set_sync_paused(paused);
        let rows: Vec<FolderRow> = self.sync.views().iter().map(|f| {
            let (keep, delete) = match f.state {
                State::MassDelete => ("Restore the files", "Delete on both sides…"),
                State::EmptySide => ("Copy the files back", ""),
                State::NeedsMerge => ("Merge both sides", ""),
                _ => ("", ""),
            };
            FolderRow {
                id: f.pair.id.as_str().into(),
                title: format!("{}  ⇄  {}", f.pair.local, f.pair.remote_label()).into(),
                detail: if f.message.is_empty() {
                    format!("Last synced {}{}", util::ago(f.pair.last_success), if paused { " · paused" } else { "" }).into()
                } else {
                    f.message.as_str().into()
                },
                tone: match f.state {
                    s if s.needs_attention() => Tone::Amber,
                    State::Error => Tone::Red,
                    State::Idle if paused || f.pair.last_success == 0.0 => Tone::Grey,
                    State::Idle => Tone::Green,
                    _ => Tone::Blue,
                },
                keep_label: keep.into(),
                delete_label: delete.into(),
            }
        }).collect();
        self.window.set_folders(ModelRc::new(VecModel::from(rows)));
    }

    fn confirm_delete(&self, id: &str) {
        let id = id.to_string();
        let text = format!(
            "The deletions will be carried over to the other side. Files removed from Drive go to Drive's trash; \
             files removed here are kept for {} days in\n{}", sync::BACKUP_DAYS, sync::backup_root(&id).display());
        self.ask("Delete on both sides?", &text, "Delete on both sides", move |app| {
            app.sync.request(&id, Request { force: true, ..Default::default() });
        });
    }

    fn remove_folder(&self, id: &str) {
        let Some(folder) = self.sync.views().into_iter().find(|f| f.pair.id == id) else { return };
        let text = format!("{} will no longer be synced. No files are deleted on either side.", folder.pair.local);
        self.ask("Stop syncing?", &text, "Stop syncing", move |app| app.sync.remove(&folder.pair.id));
    }

    fn begin_add(&self) {
        self.window.set_add_local(SharedString::new());
        self.window.set_add_new_name(SharedString::new());
        let mut places = vec![rclone::MY_DRIVE.to_string()];
        places.extend(self.config().account_computers().into_iter().map(|(_, name)| name));
        self.window.set_add_places(ModelRc::new(VecModel::from(places.iter().map(Into::into).collect::<Vec<SharedString>>())));
        self.window.set_add_place(0);
        self.window.set_adding(true);
        self.browse_remote(String::new());
    }

    fn browse_remote(&self, path: String) {
        self.window.set_add_remote(path.as_str().into());
        self.window.set_add_children(ModelRc::default());
        self.window.set_add_loading(true);
        self.validate_add();
        let root = rclone::root(&self.config().account, &self.add_computer_id());
        let asked = (self.window.get_add_place(), path.clone());
        background(move || rclone::list_dirs(&root, &path), move |app, result| {
            if (app.window.get_add_place(), app.window.get_add_remote().to_string()) != asked {
                return; // moved on meanwhile
            }
            app.window.set_add_loading(false);
            match result {
                Ok(names) => {
                    let names: Vec<SharedString> = names.iter().map(Into::into).collect();
                    app.window.set_add_children(ModelRc::new(VecModel::from(names)));
                }
                Err(e) => app.window.set_add_problem(e.to_string().into()),
            }
        });
    }

    /// The computer chosen in the "add" dialog: (folder ID, name), or None for My Drive
    fn chosen_computer(&self) -> Option<(String, String)> {
        let index = usize::try_from(self.window.get_add_place()).ok()?.checked_sub(1)?;
        self.config().account_computers().into_iter().nth(index)
    }

    fn add_computer_id(&self) -> String {
        self.chosen_computer().map(|(id, _)| id).unwrap_or_default()
    }

    fn add_target(&self) -> String {
        let (base, name) = (self.window.get_add_remote(), self.window.get_add_new_name());
        [base.as_str(), name.trim()].iter().filter(|p| !p.is_empty()).copied().collect::<Vec<_>>().join("/")
    }

    fn validate_add(&self) -> bool {
        let (local, name, s) = (self.window.get_add_local(), self.window.get_add_new_name(), self.config());
        let problem = if name.contains('/') || matches!(name.trim(), "." | "..") {
            Some("Folder names can't contain “/”.".to_string())
        } else {
            (!local.is_empty()).then(|| sync::check_local_folder(&local, &s)).flatten()
                .or_else(|| sync::check_remote_folder(&s.account, &self.add_computer_id(), &self.add_target(), &s))
        };
        let ok = problem.is_none() && !local.is_empty();
        self.window.set_add_problem(problem.unwrap_or_default().into());
        ok
    }

    fn confirm_add(&self) {
        if !self.validate_add() {
            return;
        }
        let mut pair = SyncPair::new(&self.window.get_add_local(), &self.config().account, &self.add_target());
        (pair.computer_id, pair.computer_name) = self.chosen_computer().unwrap_or_default();
        self.window.set_adding(false);
        let id = pair.id.clone();
        settings::update(&self.settings, |s| s.pairs.push(pair));
        self.sync.reload();
        self.sync.request(&id, Request { manual: true, ..Default::default() });
    }

    // --- events ---

    fn event(self: &Rc<Self>, event: Event) {
        match event {
            Event::FolderOpened(folder) => return self.thumbs.opened(&folder),
            Event::MountChanged => self.show_mount(),
            Event::SyncChanged => self.show_folders(),
            Event::Activity(items) => self.show_activity(&items),
            Event::Transfers(lines) => {
                self.transferring.set(!lines.is_empty());
                let text = if lines.is_empty() { "Nothing is being transferred".into() } else { lines.join("\n") };
                self.window.set_transfers_text(text.into());
            }
            Event::Attention { folder, message } => self.notify(&format!("{folder} needs your attention"), &message),
        }
        self.refresh_tray();
    }

    fn show_mount(&self) {
        let (status, w) = (self.mount.status(), &self.window);
        let (tone, title) = match status.phase {
            Phase::Mounted => (Tone::Green, "Connected"),
            Phase::Starting => (Tone::Blue, "Connecting…"),
            Phase::Stopping => (Tone::Amber, "Disconnecting…"),
            Phase::Error => (Tone::Red, "Not connected"),
            Phase::Stopped => (Tone::Grey, "Disconnected"),
        };
        w.set_tone(tone);
        w.set_status_title(title.into());
        w.set_mounted(status.phase == Phase::Mounted);
        w.set_can_retry(matches!(status.phase, Phase::Error | Phase::Stopped));
        w.set_status_detail(match status.phase {
            Phase::Mounted => format!("Your files are in {}", self.config().mountpoint).into(),
            Phase::Error => format!("{}\nTrying again automatically.", status.message).into(),
            _ => status.message.as_str().into(),
        });
        let mut last = self.last_error.borrow_mut();
        if status.phase == Phase::Error && *last != status.message {
            self.notify("Google Drive is not connected", &status.message);
            *last = status.message;
        } else if status.phase == Phase::Mounted {
            last.clear();
        }
    }

    fn show_activity(&self, items: &[Activity]) {
        for item in items {
            let mut line = format!("{}   {}   {}", util::clock(), item.action, item.name);
            if !item.error.is_empty() {
                line += &format!("   failed: {}", item.error);
            } else if item.size > 0 {
                line += &format!("   ({})", util::human_size(item.size as f64));
            }
            self.activity.insert(0, line.into());
        }
        while self.activity.row_count() > ACTIVITY_LIMIT {
            self.activity.remove(ACTIVITY_LIMIT);
        }
    }

    fn open_folder(&self) {
        util::open(&self.config().mountpoint);
    }

    // --- commands from the file manager and second launches ---

    pub fn handle(self: &Rc<Self>, message: &ipc::Message) {
        match message.command.as_str() {
            "show" => self.present(),
            "quit" => self.quit(false),
            "open-web" => self.with_web_address(&message.path, |_, url| util::open(url)),
            "copy-link" => self.with_web_address(&message.path, |app, url| app.copy(url)),
            _ => {}
        }
    }

    fn with_web_address(self: &Rc<Self>, path: &str, then: fn(&Rc<App>, &str)) {
        match drive_target(Path::new(path), &self.config()) {
            None => self.notify("Not in Google Drive", &format!("{path} is not in your Drive folder or a synced folder.")),
            Some(target) if target.is_empty() => then(self, "https://drive.google.com"),
            Some(target) => background(move || rclone::web_url(&target), move |app, result| match result {
                Ok(url) => then(app, &url),
                Err(e) => app.notify("Can't get the link", &e.to_string()),
            }),
        }
    }

    fn copy(&self, text: &str) {
        // Kept for the life of the app: on Linux the owner serves the clipboard's content.
        let mut slot = self.clipboard.borrow_mut();
        if slot.is_none() {
            *slot = arboard::Clipboard::new().map_err(|e| log::warn!("clipboard: {e}")).ok();
        }
        match slot.as_mut().map(|c| c.set_text(text)) {
            Some(Ok(())) => self.notify("Link copied", "Only people who already have access can open it."),
            _ => self.notify("Can't copy the link", text),
        }
    }

    // --- quitting ---

    pub fn quit(self: &Rc<Self>, ask: bool) {
        let pending = self.mount.status().pending_uploads;
        if ask && pending > 0 {
            let text = format!("{pending} file(s) are still waiting to upload. If you quit now, they will upload the next time the app runs.");
            return self.ask("Uploads are not finished", &text, "Quit anyway", |app| app.quit(false));
        }
        if self.quitting.replace(true) {
            return;
        }
        self.signin.take();
        let _ = self.window.hide();
        if let Some(tray) = self.tray.take() {
            tray.shutdown();
        }
        let (mount, sync) = (self.mount.clone(), self.sync.clone());
        std::thread::spawn(move || {
            sync.stop();
            mount.stop();
            let _ = slint::quit_event_loop();
        });
    }
}

fn pick_folder(title: &'static str, then: impl FnOnce(&Rc<App>, String) + Send + 'static) {
    background(
        move || rfd::FileDialog::new().set_title(title).set_directory(util::home()).pick_folder(),
        move |app, picked| {
            if let Some(path) = picked {
                then(app, path.to_string_lossy().into_owned());
            }
        },
    );
}

/// rclone target for a local path inside the mount or a synced folder; "" for the mount root.
pub fn drive_target(path: &Path, settings: &Settings) -> Option<String> {
    let path = util::absolute(path);
    let below = |base: &str| path.strip_prefix(util::absolute(Path::new(base))).ok().map(PathBuf::from);
    if let Some(rest) = below(&settings.mountpoint) {
        let mut parts = rest.components();
        let Some(top) = parts.next() else { return Some(String::new()) };
        let base = settings.upstreams.get(top.as_os_str().to_str()?)?;
        return Some(format!("{base}{}", parts.as_path().to_str()?));
    }
    settings.pairs.iter().find_map(|pair| {
        let rest = below(&pair.local)?;
        let inside: Vec<_> = [pair.remote_path.as_str(), rest.to_str()?].into_iter().filter(|p| !p.is_empty()).collect();
        Some(format!("{}:{}", rclone::root(&pair.remote, &pair.computer_id), inside.join("/")))
    })
}

fn set_autostart(enabled: bool) -> anyhow::Result<()> {
    let file = paths::autostart_file();
    if !enabled {
        return match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        };
    }
    let exe = std::env::current_exe()?;
    std::fs::create_dir_all(file.parent().expect("autostart file has a folder"))?;
    let exe = exe.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%");
    std::fs::write(file, format!(
        "[Desktop Entry]\nType=Application\nName={APP_NAME}\nIcon={APP_ID}\nExec=\"{exe}\" --background\nX-GNOME-Autostart-enabled=true\n"))?;
    Ok(())
}

fn setup_logging(verbose: bool) -> anyhow::Result<()> {
    use simplelog::{ColorChoice, CombinedLogger, ConfigBuilder, LevelFilter, SharedLogger, TermLogger, TerminalMode, WriteLogger};
    std::fs::create_dir_all(paths::state_dir())?;
    let file = paths::state_dir().join("app.log");
    if file.metadata().is_ok_and(|m| m.len() > 1_000_000) {
        std::fs::rename(&file, file.with_extension("log.1"))?;
    }
    let mut config = ConfigBuilder::new();
    config.set_time_format_rfc3339().add_filter_allow_str("gdrive_desktop");
    let out = std::fs::OpenOptions::new().create(true).append(true).open(file)?;
    let mut loggers: Vec<Box<dyn SharedLogger>> = vec![WriteLogger::new(LevelFilter::Info, config.build(), out)];
    if verbose {
        loggers.push(TermLogger::new(LevelFilter::Debug, config.build(), TerminalMode::Stderr, ColorChoice::Auto));
    }
    CombinedLogger::init(loggers)?;
    Ok(())
}

const USAGE: &str = "Unofficial Google Drive client for Linux

Usage: gdrive-desktop [OPTION]

  --background       start without showing the window
  --open-web PATH    open a Drive file in the browser
  --copy-link PATH   copy the web address of a Drive file
  --quit             stop the running app
  --verbose          also log to the terminal
  --version          show the version
  --help             show this help";

pub fn main() -> ExitCode {
    let (mut background, mut verbose, mut command) = (false, false, None);
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str().unwrap_or_default() {
            "--background" => background = true,
            "--verbose" => verbose = true,
            "--quit" => command = Some(("quit", String::new())),
            "--version" => {
                println!("{}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            option @ ("--open-web" | "--copy-link") => {
                let Some(path) = args.next() else {
                    eprintln!("{option} needs a path");
                    return ExitCode::from(2);
                };
                let path = util::absolute(Path::new(&path)).to_string_lossy().into_owned();
                command = Some((if option == "--open-web" { "open-web" } else { "copy-link" }, path));
            }
            _ => {
                eprintln!("Unknown option: {}\n\n{USAGE}", arg.to_string_lossy());
                return ExitCode::from(2);
            }
        }
    }
    match run(background, verbose, command) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{APP_NAME}: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(background: bool, verbose: bool, command: Option<(&str, String)>) -> anyhow::Result<ExitCode> {
    paths::prepare_runtime_dir()?;
    if let Some((command, path)) = command {
        if ipc::send(command, &path) {
            return Ok(ExitCode::SUCCESS);
        }
        anyhow::bail!("not running");
    }
    if ipc::send(if background { "none" } else { "show" }, "") {
        return Ok(ExitCode::SUCCESS);
    }
    setup_logging(verbose)?;
    if let Some(problem) = rclone::check_requirements() {
        rfd::MessageDialog::new().set_level(rfd::MessageLevel::Error).set_title(APP_NAME).set_description(&problem).show();
        anyhow::bail!(problem);
    }
    slint::BackendSelector::new().select()?; // must come before setting the ID
    slint::set_xdg_app_id(APP_ID)?; // lets the desktop find our icon

    let app = App::start(Settings::load(), true)?;
    ipc::listen(|message| on_ui(move |app| app.handle(&message)))?;
    // Log-out and Ctrl+C: unmount cleanly.
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGTERM, SIGINT, SIGHUP])?;
    std::thread::spawn(move || {
        for _ in signals.forever() {
            on_ui(|app| app.quit(false));
        }
    });
    if !background || app.config().account.is_empty() {
        app.present();
    }
    slint::run_event_loop_until_quit()?;
    Ok(ExitCode::SUCCESS)
}
