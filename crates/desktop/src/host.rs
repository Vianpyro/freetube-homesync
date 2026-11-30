//! The OS behind `cli::Host` for the tray: ticks go to the event loop, waits can be cut short.
use std::{future::Future, sync::Arc, time::Duration};

use ftsync_client::{
    app::NoDataDir,
    auth::KeyringStore,
    cli::Host,
    config::Config,
    daemon::{Line, TickResult},
    datadir::FsDataDir,
    os::Os,
    probe::SysinfoProbe,
};
use ftsync_desktop::view::{TickSummary, Update};
use tao::event_loop::EventLoopProxy;
use tokio::sync::{Notify, watch};
use tray_icon::menu::MenuId;

#[derive(Debug)]
pub enum UiEvent {
    Tick(TickSummary),
    Menu(MenuId),
    Update(Option<Update>),
    Refresh,
}

pub struct DesktopHost {
    pub os: Os,
    pub proxy: EventLoopProxy<UiEvent>,
    /// Ends the current wait of `run`: "Synchroniser maintenant", or a login.
    pub wake: Arc<Notify>,
    pub stop: watch::Receiver<bool>,
}

impl Host for DesktopHost {
    type Secrets = KeyringStore;
    type Data = FsDataDir;
    type Probe = SysinfoProbe;

    fn secret_store(&self, url: &str) -> KeyringStore {
        self.os.secret_store(url)
    }

    fn data_dir(&self, config: &Config) -> Result<FsDataDir, NoDataDir> {
        self.os.data_dir(config)
    }

    fn probe(&self, config: &Config) -> SysinfoProbe {
        self.os.probe(config)
    }

    fn open_browser(&self, url: &str) -> bool {
        self.os.open_browser(url)
    }

    fn print(&self, line: Line) {
        let (Line::Out(text) | Line::Err(text)) = line;
        tracing::info!("{text}");
    }

    fn shutdown(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut stop = self.stop.clone();
        async move {
            let _ = stop.wait_for(|s| *s).await;
        }
    }

    fn tick_seen(&self, result: &TickResult) {
        let _ = self
            .proxy
            .send_event(UiEvent::Tick(TickSummary::of(result)));
    }

    fn sleep(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        let wake = Arc::clone(&self.wake);
        async move {
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = wake.notified() => {}
            }
        }
    }
}
