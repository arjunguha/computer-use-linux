//! The tray lives on the session bus. Only the winit thread owns the view.
use ksni::{menu::StandardItem, MenuItem, Tray, TrayMethods};
use tokio::sync::watch;
use winit::event_loop::EventLoopProxy;

pub(super) enum Action {
    Toggle,
    Available(bool),
    Quit,
}

const ICON: &str = "agent-sh-computer-use-symbolic";

// Give the desktop a scalable, recolorable icon even for an uninstalled binary.
fn icon_directory() -> std::io::Result<tempfile::TempDir> {
    let dir = tempfile::tempdir_in(
        std::env::var_os("XDG_RUNTIME_DIR")
            .ok_or_else(|| std::io::Error::other("missing XDG_RUNTIME_DIR"))?,
    )?;
    std::fs::write(
        dir.path().join(format!("{ICON}.svg")),
        include_bytes!("agent-sh-computer-use-symbolic.svg"),
    )?;
    Ok(dir)
}

struct Indicator {
    icons: Option<tempfile::TempDir>,
    events: EventLoopProxy<Action>,
    title: String,
    visible: bool,
}

impl Tray for Indicator {
    fn id(&self) -> String {
        format!("agent-sh-computer-use-{}", std::process::id())
    }

    fn title(&self) -> String {
        self.title.clone()
    }

    fn icon_name(&self) -> String {
        if self.icons.is_some() {
            ICON
        } else {
            "video-display-symbolic"
        }
        .into()
    }

    fn icon_theme_path(&self) -> String {
        self.icons
            .as_ref()
            .map(|dir| dir.path().to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn activate(&mut self, _: i32, _: i32) {
        let _ = self.events.send_event(Action::Toggle);
    }

    fn secondary_activate(&mut self, x: i32, y: i32) {
        self.activate(x, y);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: self.title(),
                enabled: false,
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: if self.visible {
                    "Hide Window"
                } else {
                    "Show Window"
                }
                .into(),
                activate: Box::new(|tray: &mut Self| tray.activate(0, 0)),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.events.send_event(Action::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }

    fn watcher_offline(&self, _: ksni::OfflineReason) -> bool {
        self.events.send_event(Action::Available(false)).is_ok()
    }

    fn watcher_online(&self) {
        let _ = self.events.send_event(Action::Available(true));
    }
}

pub(super) async fn run(
    events: EventLoopProxy<Action>,
    title: String,
    mut visible: watch::Receiver<bool>,
) {
    let tray = Indicator {
        icons: icon_directory()
            .map_err(|err| eprintln!("Using stock tray icon: {err}"))
            .ok(),
        events: events.clone(),
        title,
        visible: false,
    };
    let handle = match tray.spawn().await {
        Ok(handle) => handle,
        Err(e) => {
            eprintln!("Could not start system tray indicator: {e}");
            let _ = events.send_event(Action::Available(false));
            return;
        }
    };
    while visible.changed().await.is_ok() {
        let shown = *visible.borrow_and_update();
        if handle.update(|tray| tray.visible = shown).await.is_none() {
            let _ = events.send_event(Action::Available(false));
            return;
        }
    }
    handle.shutdown().await;
}
