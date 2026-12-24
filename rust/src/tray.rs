//! System tray icon (StatusNotifierItem, as used by KDE and most other desktops).

use ksni::menu::{MenuItem, StandardItem};

use crate::icons::{tray_pixmaps, Badge};
use crate::{APP_ID, APP_NAME};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Toggle,
    Show,
    OpenFolder,
    SyncNow,
    TogglePause,
    Quit,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TrayState {
    pub badge: Badge,
    pub text: String,
    pub mounted: bool,
    pub has_folders: bool,
    pub paused: bool,
}

pub struct Tray {
    pub state: TrayState,
    pub act: Box<dyn Fn(Action) + Send>,
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        APP_ID.into()
    }

    fn title(&self) -> String {
        APP_NAME.into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        tray_pixmaps(self.state.badge)
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip { title: APP_NAME.into(), description: self.state.text.clone(), ..Default::default() }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        (self.act)(Action::Toggle);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let item = |label: &str, enabled: bool, action: Action| -> MenuItem<Self> {
            StandardItem {
                label: label.into(),
                enabled,
                activate: Box::new(move |t: &mut Self| (t.act)(action)),
                ..Default::default()
            }
            .into()
        };
        let s = &self.state;
        vec![
            StandardItem { label: s.text.replace('_', "__"), enabled: false, ..Default::default() }.into(),
            MenuItem::Separator,
            item("Open Drive folder", s.mounted, Action::OpenFolder),
            item("Show window", true, Action::Show),
            MenuItem::Separator,
            item("Sync folders now", s.has_folders, Action::SyncNow),
            item(if s.paused { "Resume folder sync" } else { "Pause folder sync" }, s.has_folders, Action::TogglePause),
            MenuItem::Separator,
            item("Quit", true, Action::Quit),
        ]
    }
}
