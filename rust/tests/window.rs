//! Drives the complete app without a display, on a tiny software-rendered platform.
//! With SHOTS=<folder>, also saves a picture of every page there.
mod common;

use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{names, read, write, Env};
use gdrive_desktop::app::App;
use gdrive_desktop::icons::{tray_pixmaps, Badge};
use gdrive_desktop::mount::{mount_entry, Phase};
use gdrive_desktop::settings::Settings;
use gdrive_desktop::sync::State;
use gdrive_desktop::ui::AppWindow;
use gdrive_desktop::ipc;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{EventLoopProxy, Platform, WindowAdapter};
use slint::{ComponentHandle, EventLoopError, Model, PhysicalSize, PlatformError, Rgb8Pixel, SharedPixelBuffer};

type Job = Box<dyn FnOnce() + Send>;
type Jobs = Arc<Mutex<VecDeque<Job>>>;

struct Headless {
    window: Rc<MinimalSoftwareWindow>,
    jobs: Jobs,
    quit: Arc<Mutex<bool>>,
    start: Instant,
}

struct Proxy(Jobs, Arc<Mutex<bool>>);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        *self.1.lock().unwrap() = true;
        Ok(())
    }
    fn invoke_from_event_loop(&self, job: Job) -> Result<(), EventLoopError> {
        self.0.lock().unwrap().push_back(job);
        Ok(())
    }
}

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.start.elapsed()
    }
    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(self.jobs.clone(), self.quit.clone())))
    }
}

struct Ui {
    window: Rc<MinimalSoftwareWindow>,
    jobs: Jobs,
    quit: Arc<Mutex<bool>>,
}

impl Ui {
    fn new() -> Self {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        window.set_size(PhysicalSize::new(880, 660));
        let (jobs, quit) = (Jobs::default(), Arc::default());
        let platform = Headless { window: window.clone(), jobs: jobs.clone(), quit: Arc::clone(&quit), start: Instant::now() };
        slint::platform::set_platform(Box::new(platform)).unwrap();
        Self { window, jobs, quit }
    }

    fn turn(&self) {
        slint::platform::update_timers_and_animations();
        loop {
            let Some(job) = self.jobs.lock().unwrap().pop_front() else { break };
            job();
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    #[track_caller]
    fn wait(&self, what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(25);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            self.turn();
        }
    }

    fn shot(&self, name: &str) {
        let Ok(dir) = std::env::var("SHOTS") else { return };
        let settle = Instant::now() + Duration::from_millis(400);
        while Instant::now() < settle {
            self.turn();
        }
        let mut buffer = SharedPixelBuffer::<Rgb8Pixel>::new(880, 660);
        self.window.request_redraw();
        self.window.draw_if_needed(|r| { r.render(buffer.make_mut_slice(), 880); });
        let mut out = resvg::tiny_skia::Pixmap::new(880, 660).unwrap();
        for (to, from) in out.pixels_mut().iter_mut().zip(buffer.as_slice()) {
            *to = resvg::tiny_skia::PremultipliedColorU8::from_rgba(from.r, from.g, from.b, 255).unwrap();
        }
        out.save_png(format!("{dir}/{name}.png")).unwrap();
    }
}

#[test]
fn whole_app() {
    let env = Env::new();
    let ui = Ui::new();
    let docs = env.home.join("Docs");
    std::fs::create_dir(&docs).unwrap();
    std::fs::create_dir_all(env.cloud.join("Projects/2026")).unwrap();
    for i in 0..4 {
        write(docs.join(format!("d{i}")), "x");
    }

    // First run: nothing set up
    let app = App::start(Settings { show_shared_with_me: false, show_shared_drives: false, ..Default::default() }, false).unwrap();
    let w: &AppWindow = &app.window;
    app.present();
    assert!(!w.get_signed_in());
    ui.shot("1-signin");
    w.set_new_name("bad name".into());
    w.invoke_sign_in();
    assert!(w.get_sign_in_status().contains("Account names"));
    w.set_sign_in_status("".into());

    // Pick an account
    app.use_account("fake", false);
    assert!(w.get_signed_in());
    ui.wait("mount", || w.get_mounted());
    ui.wait("quota", || w.get_storage_text().contains("used"));
    assert_eq!(app.current_tray_state().badge, Badge::Ok);
    write(env.drive().join("report.pdf"), &"1".repeat(3_000_000));
    ui.wait("transfer line", || w.get_transfers_text().contains("waiting to upload"));
    ui.shot("2-home");
    ui.wait("activity", || w.get_activity().iter().any(|l| l.contains("Uploaded") && l.contains("report.pdf")));

    // Add a synced folder through the dialog
    w.set_page(1);
    w.invoke_add_folder();
    ui.wait("drive folders", || w.get_add_children().iter().any(|n| n == "Projects"));
    w.set_add_local(env.home.to_string_lossy().as_ref().into());
    w.invoke_add_changed();
    assert!(w.get_add_problem().contains("home folder"));
    w.set_add_local(docs.to_string_lossy().as_ref().into());
    w.invoke_add_changed();
    ui.shot("3-add");
    w.invoke_add_enter("Projects".into());
    ui.wait("subfolders", || w.get_add_children().iter().any(|n| n == "2026"));
    w.invoke_add_enter("2026".into());
    w.invoke_add_up();
    assert_eq!(w.get_add_remote(), "Projects");
    w.set_add_new_name("Docs".into());
    w.invoke_add_changed();
    w.invoke_add_confirm();
    assert!(!w.get_adding());
    let backup = env.cloud.join("Projects/Docs");
    ui.wait("first sync", || app.sync.views().first().is_some_and(|f| f.pair.initialized));
    assert_eq!(names(&backup).len(), 4);

    // A mass deletion asks, and a "yes" goes through
    for i in 0..3 {
        std::fs::remove_file(backup.join(format!("d{i}"))).unwrap();
    }
    ui.wait("attention", || {
        w.invoke_sync_now();
        w.get_folders().row_data(0).is_some_and(|f| !f.delete_label.is_empty())
    });
    assert_eq!(app.current_tray_state().badge, Badge::Error);
    ui.shot("4-sync");
    let id = w.get_folders().row_data(0).unwrap().id;
    w.invoke_folder_delete(id.clone());
    assert!(w.get_asking());
    ui.shot("5-ask");
    w.invoke_ask_answer(false);
    assert_eq!(app.sync.views()[0].state, State::MassDelete);
    w.invoke_folder_delete(id);
    w.invoke_ask_answer(true);
    ui.wait("confirmed deletion", || names(&docs) == ["d3"]);
    w.set_page(2);
    ui.shot("6-activity");
    w.set_page(3);
    ui.shot("7-settings");

    // Add and remove a computer
    let add = |name: &str, link: &str| {
        w.set_computer_name(name.into());
        w.set_computer_link(link.into());
        w.invoke_add_computer();
    };
    add("Laptop", "https://example.com/");
    assert!(w.get_computer_status().contains("isn't a Drive folder link"));
    add("My Drive", "1AbCdEfGhIjK");
    assert!(w.get_computer_status().contains("already used"));
    add("Laptop", "https://drive.google.com/drive/folders/1AbCdEfGhIjK");
    let laptop = env.home.join("GoogleDrive/Laptop");
    ui.wait("computer in the mount", || w.get_mounted() && laptop.join("report.pdf").exists());
    assert_eq!(Settings::load().computers.len(), 1);
    ui.shot("8-computers");

    // Its folders can be synced, too
    let more = env.home.join("More");
    std::fs::create_dir_all(&more).unwrap();
    write(more.join("a"), "a");
    w.invoke_add_folder();
    assert_eq!(w.get_add_places().row_count(), 2);
    w.set_add_place(1);
    w.invoke_add_place_changed();
    ui.wait("computer's folders", || w.get_add_children().iter().any(|n| n == "Projects"));
    ui.shot("9-add-computer");
    w.set_add_local(more.to_string_lossy().as_ref().into());
    w.set_add_new_name("More".into());
    w.invoke_add_changed();
    w.invoke_add_confirm();
    ui.wait("sync with the computer", || app.sync.views().iter().any(|f| f.pair.initialized && !f.pair.computer_id.is_empty()));
    let pair = Settings::load().pairs.pop().unwrap();
    assert_eq!(pair.remote_label(), format!("{}/More", pair.computer_name));
    assert!(pair.target().contains(",root_folder_id="));
    w.invoke_remove_computer("Laptop".into());
    w.invoke_ask_answer(true);
    ui.wait("computer gone", || w.get_mounted() && !laptop.exists() && env.drive().exists());
    assert!(Settings::load().computers.is_empty() && env.cloud.join("report.pdf").exists());

    // Settings reach the disk
    w.set_up_limit(512);
    w.invoke_limits_changed();
    w.set_autostart(true);
    w.invoke_autostart_changed();
    assert_eq!(Settings::load().upload_limit_mb, 0.5);
    assert!(read(env.home.join(".config/autostart/gdrive-desktop.desktop")).contains("--background"));

    // Second launch, then quit over IPC
    ipc::listen({
        let jobs = ui.jobs.clone();
        move |m| jobs.lock().unwrap().push_back(Box::new(move || HANDLE.with(|h| h.borrow().as_ref().unwrap().handle(&m))))
    })
    .unwrap();
    HANDLE.with(|h| *h.borrow_mut() = Some(app.clone()));
    w.hide().unwrap();
    assert!(ipc::send("show", ""));
    ui.wait("window from second launch", || w.window().is_visible());
    assert!(ipc::send("quit", ""));
    // Hiding the last window signals "quit" on this test platform, so look at the mount too.
    ui.wait("quit", || app.mount.status().phase == Phase::Stopped && *ui.quit.lock().unwrap());
    assert!(mount_entry(&env.home.join("GoogleDrive").to_string_lossy()).is_none());
    HANDLE.with(|h| h.borrow_mut().take());

    for badge in [Badge::Ok, Badge::Busy, Badge::Paused, Badge::Error] {
        let icons = tray_pixmaps(badge);
        assert!(icons.iter().all(|i| i.data.len() == (i.width * i.height * 4) as usize && i.data.iter().any(|b| *b != 0)));
    }
}

thread_local! {
    static HANDLE: std::cell::RefCell<Option<Rc<App>>> = const { std::cell::RefCell::new(None) };
}
