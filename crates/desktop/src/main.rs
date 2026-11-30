//! `freetube-homesync`: the tray. `run` syncs on a background runtime and the menu's actions
//! run there too, so the event loop never waits on the network or on a dialog.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod host;

use std::{
    fs::File,
    panic::AssertUnwindSafe,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use ftsync_client::{
    app::{check_url, now_ms},
    cli::{Cmd, Paths, execute, exit_status},
    config::Config,
    os::Os,
};
use ftsync_desktop::{
    dialog, icon,
    session::{self, AppLock, Autostart},
    update,
    view::{
        Action, Health, TickSummary, TrayView, Update, confirm_question, menu_changed, snapshot,
        view,
    },
};
use host::{DesktopHost, UiEvent};
use tao::{
    event::{Event, StartCause},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
};
use tinyfiledialogs::MessageBoxIcon;
use tokio::{
    runtime::Handle,
    sync::{Notify, watch},
};
use tracing_subscriber::EnvFilter;
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem},
};

/// The status once `run` ended without a Quit (it failed, or panicked).
const STOPPED: &str = "La synchronisation s'est arrêtée : relancez FreeTube HomeSync.";

/// What the actions share, on the runtime's threads.
struct App {
    paths: Paths,
    handle: Handle,
    proxy: EventLoopProxy<UiEvent>,
    wake: Arc<Notify>,
    stop: watch::Receiver<bool>,
    /// `None` when session start is managed elsewhere, or cannot be registered.
    autostart: Option<Autostart>,
}

impl App {
    fn host(&self) -> DesktopHost {
        DesktopHost {
            os: Os::new(&self.paths),
            proxy: self.proxy.clone(),
            wake: Arc::clone(&self.wake),
            stop: self.stop.clone(),
        }
    }

    /// Runs `cmd` as the CLI would; false, once the user has been told why, when it failed.
    fn command(&self, cmd: Cmd) -> bool {
        let result = self
            .handle
            .block_on(execute(cmd, &self.paths, &self.host()));
        if let (_, Some(message)) = exit_status(&result) {
            error(&message);
            return false;
        }
        true
    }
}

fn main() {
    let paths = Paths::of_user().unwrap_or_else(|e| fatal(&format!("Erreur : {e}")));
    // Never dropped: `run` below does not return, and the process exit releases it.
    let _lock = match AppLock::acquire(&paths.state) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            dialog::message("FreeTube HomeSync est déjà lancé.", MessageBoxIcon::Info);
            return;
        }
        Err(e) => fatal(&format!("Erreur : {e}")),
    };
    // After the lock, so that a second launch leaves the first one's log alone.
    log_to(&paths.state);
    // A panic is invisible without a console: put it in the log too.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("{info}");
        default_hook(info);
    }));
    let managed = session::managed(std::env::var("FTSYNC_AUTOSTART_MANAGED").ok().as_deref());
    let autostart = if managed {
        None
    } else {
        Autostart::for_current_exe()
            .inspect_err(|e| tracing::warn!("session start cannot be registered: {e}"))
            .ok()
    };
    let event_loop = EventLoopBuilder::<UiEvent>::with_user_event().build();
    let runtime =
        tokio::runtime::Runtime::new().unwrap_or_else(|e| fatal(&format!("Erreur : {e}")));
    let (stop_tx, stop) = watch::channel(false);
    let app = Arc::new(App {
        paths,
        handle: runtime.handle().clone(),
        proxy: event_loop.create_proxy(),
        wake: Arc::default(),
        stop,
        autostart,
    });
    let done = start_run(&app);
    if !managed {
        app.handle.spawn(watch_updates(app.proxy.clone()));
    }
    #[cfg(unix)]
    app.handle.spawn(quit_on_signal(app.proxy.clone()));
    // Nobody reads tray icon events and the default sink is an unbounded channel: drop them.
    TrayIconEvent::set_event_handler(Some(|_| {}));
    let proxy = app.proxy.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
        let _ = proxy.send_event(UiEvent::Menu(e.id));
    })));

    let (mut shown, mut health, mut latest) = (None::<Shown>, Health::default(), None);
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) | Event::UserEvent(UiEvent::Refresh) => {}
            Event::UserEvent(UiEvent::Tick(t)) => {
                health = std::mem::take(&mut health).after(&t, now_ms());
            }
            // A failed check does not withdraw a version already offered.
            Event::UserEvent(UiEvent::Update(u)) => latest = u.or(latest.take()),
            Event::UserEvent(UiEvent::Menu(menu_id)) => {
                match shown.as_ref().and_then(|s| action(&s.view, &menu_id)) {
                    Some(Action::Quit) => {
                        let _ = stop_tx.send(true);
                        // A tick in flight ends first; past 5 s, leave anyway.
                        let _ = done.recv_timeout(Duration::from_secs(5));
                        shown = None;
                        *control_flow = ControlFlow::Exit;
                        return;
                    }
                    Some(a) => act(&app, a),
                    None => {}
                }
            }
            _ => return,
        }
        refresh(&app, &mut shown, &health, latest.as_ref());
    });
}

/// The tray, the entries whose text changes in place, and what it shows.
struct Shown {
    tray: TrayIcon,
    entries: Entries,
    view: TrayView,
}

struct Entries {
    status: MenuItem,
    last_sync: MenuItem,
    autostart: Option<CheckMenuItem>,
}

/// Reads the snapshot again and shows it, touching only what changed. The first call builds
/// the tray (once the loop runs, as tray-icon's tao example does) and, on a first run, logs in.
fn refresh(app: &Arc<App>, shown: &mut Option<Shown>, health: &Health, latest: Option<&Update>) {
    let autostart = app.autostart.as_ref().map(Autostart::is_enabled);
    let snap = snapshot(&app.paths, health, latest, autostart);
    let v = view(&snap);
    let Some(s) = shown else {
        let (menu, entries) = menu(&v);
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_icon(icon_of(&v))
            .with_tooltip(&v.tooltip)
            .build()
            .unwrap_or_else(|e| fatal(&format!("Erreur : {e}")));
        *shown = Some(Shown {
            tray,
            entries,
            view: v,
        });
        if !snap.configured {
            act(app, Action::Login);
        }
        return;
    };
    if menu_changed(&s.view, &v) {
        let (menu, entries) = menu(&v);
        s.tray.set_menu(Some(Box::new(menu)));
        s.entries = entries;
    } else {
        if s.view.status != v.status {
            s.entries.status.set_text(&v.status);
        }
        if s.view.last_sync != v.last_sync {
            s.entries.last_sync.set_text(&v.last_sync);
        }
        // Also after a click, which ticks the box whether or not the registration worked.
        if let (Some(check), Some(on)) = (&s.entries.autostart, v.autostart) {
            check.set_checked(on);
        }
    }
    if s.view.icon != v.icon {
        log_err("icon", s.tray.set_icon(Some(icon_of(&v))));
    }
    if s.view.tooltip != v.tooltip {
        log_err("tooltip", s.tray.set_tooltip(Some(&v.tooltip)));
    }
    s.view = v;
}

/// `run` on its own thread, since its future is not `Send`; the channel says when it ended.
fn start_run(app: &Arc<App>) -> mpsc::Receiver<()> {
    let (done_tx, done) = mpsc::channel();
    let app = Arc::clone(app);
    std::thread::spawn(move || {
        // The panic hook has logged a panic already.
        let run = std::panic::catch_unwind(AssertUnwindSafe(|| {
            app.handle
                .block_on(execute(Cmd::Run, &app.paths, &app.host()))
        }));
        if let Ok(Err(e)) = &run {
            tracing::error!("run stopped: {e}");
        }
        if !*app.stop.borrow() {
            let why = TickSummary::Setup(STOPPED.into());
            let _ = app.proxy.send_event(UiEvent::Tick(why));
        }
        let _ = done_tx.send(());
    });
    done
}

/// On a blocking thread of the runtime: dialogs block, and so may the commands.
fn act(app: &Arc<App>, action: Action) {
    let app = Arc::clone(app);
    app.handle.clone().spawn_blocking(move || {
        match action {
            Action::SyncNow => app.wake.notify_one(),
            Action::Login => login(&app),
            Action::ConfirmDeletions => unblock(&app, false),
            Action::Restore => unblock(&app, true),
            Action::OpenUpdate(url) => {
                if let Err(e) = webbrowser::open(&url) {
                    error(&format!("Erreur : {e}"));
                }
            }
            Action::ToggleAutostart => {
                if let Some(a) = &app.autostart
                    && let Err(e) = a.set(!a.is_enabled())
                {
                    error(&format!("Erreur : {e}"));
                }
            }
            // The event loop handles it.
            Action::Quit => {}
        }
        let _ = app.proxy.send_event(UiEvent::Refresh);
    });
}

/// Set while a login runs: a second click would open a second address box.
static LOGIN_BUSY: AtomicBool = AtomicBool::new(false);

struct LoginBusy;

impl Drop for LoginBusy {
    fn drop(&mut self) {
        LOGIN_BUSY.store(false, Ordering::SeqCst);
    }
}

/// The address box's starting text. Never empty: with an empty default, zenity and yad mask
/// the field like a password.
fn address_default(current: Option<&str>) -> String {
    current
        .filter(|url| !url.is_empty())
        .unwrap_or("https://")
        .to_owned()
}

fn login(app: &App) {
    if LOGIN_BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let _busy = LoginBusy;
    #[cfg(windows)]
    if vbscript_missing() {
        error(
            "VBScript est désactivé sur cet ordinateur : la fenêtre de saisie de l'adresse ne \
             peut pas s'ouvrir.\nConnectez-vous depuis un terminal : ftsync login https://…",
        );
        return;
    }
    let current = Config::load(&app.paths.config)
        .ok()
        .and_then(|c| c.server_url);
    let first = current.is_none();
    let mut answer = address_default(current.as_deref());
    let server_url = loop {
        let Some(input) = dialog::input("Adresse du serveur de synchronisation :", &answer) else {
            return;
        };
        match check_url(&input) {
            Ok(url) => break url,
            Err(e) => {
                error(&format!(
                    "Adresse invalide : elle doit commencer par https:// \
                     (ex. https://freetube.example.com).\n{e}"
                ));
                answer = address_default(Some(&input));
            }
        }
    };
    if !app.command(Cmd::Login { server_url }) {
        return;
    }
    app.wake.notify_one();
    // Spec: the client registers for session start, from its first login on.
    if first
        && let Some(a) = &app.autostart
        && let Err(e) = a.set(true)
    {
        tracing::warn!("session start not registered: {e}");
    }
}

/// `ConfirmDeletions`, or with `restore` the `Restore`, once the user said yes.
fn unblock(app: &App, restore: bool) {
    let blocked = app
        .paths
        .store()
        .load()
        .map(|(s, _)| s.blocked)
        .unwrap_or_default();
    if blocked.is_empty() {
        return;
    }
    let yes = dialog::ask(&confirm_question(restore, &blocked));
    let cmd = if restore {
        Cmd::Restore
    } else {
        Cmd::ConfirmDeletions
    };
    if yes && app.command(cmd) {
        app.wake.notify_one();
    }
}

/// The Windows input box runs a generated .vbs: without VBScript it never returns.
#[cfg(windows)]
fn vbscript_missing() -> bool {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    !Path::new(&root).join(r"System32\vbscript.dll").exists()
}

async fn watch_updates(proxy: EventLoopProxy<UiEvent>) {
    let client = reqwest::Client::new();
    tokio::time::sleep(Duration::from_secs(10)).await;
    loop {
        let _ = proxy.send_event(UiEvent::Update(update::latest(&client).await));
        tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
    }
}

/// SIGTERM, SIGINT and SIGHUP quit like the menu, so a logout closes the tray cleanly.
#[cfg(unix)]
async fn quit_on_signal(proxy: EventLoopProxy<UiEvent>) {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int), Ok(mut hup)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
        signal(SignalKind::hangup()),
    ) else {
        tracing::warn!("signals not watched: the session's end will kill the tray");
        return;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
        _ = hup.recv() => {}
    }
    let _ = proxy.send_event(UiEvent::Menu(id(&Action::Quit)));
    // Under the session's own deadline (systemd escalates after 5 s): the event loop may be
    // stuck on a compositor that is itself going away, so leave on time rather than be killed.
    tokio::time::sleep(Duration::from_secs(2)).await;
    std::process::exit(0);
}

/// A menu entry's id names its action, so ids stay stable across menu rebuilds.
fn id(a: &Action) -> MenuId {
    MenuId::new(format!("{a:?}"))
}

fn action(v: &TrayView, menu_id: &MenuId) -> Option<Action> {
    v.items
        .iter()
        .map(|(_, a)| a)
        .chain([&Action::ToggleAutostart])
        .find(|a| id(a) == *menu_id)
        .cloned()
}

fn menu(v: &TrayView) -> (Menu, Entries) {
    let menu = Menu::new();
    let add = |item: &dyn IsMenuItem| log_err("menu", menu.append(item));
    let entries = Entries {
        status: MenuItem::new(&v.status, false, None),
        last_sync: MenuItem::new(&v.last_sync, false, None),
        autostart: v.autostart.map(|on| {
            CheckMenuItem::with_id(
                id(&Action::ToggleAutostart),
                "Lancer à l'ouverture de session",
                true,
                on,
                None,
            )
        }),
    };
    add(&entries.status);
    add(&entries.last_sync);
    add(&PredefinedMenuItem::separator());
    for (label, a) in &v.items {
        if *a == Action::Quit {
            if let Some(check) = &entries.autostart {
                add(check);
            }
            add(&PredefinedMenuItem::separator());
        }
        add(&MenuItem::with_id(id(a), label, true, None));
    }
    (menu, entries)
}

fn icon_of(v: &TrayView) -> Icon {
    let (px, w, h) = icon::rgba(v.icon);
    Icon::from_rgba(px, w, h).expect("icon::rgba makes a valid 32x32 RGBA icon")
}

fn log_err<E: std::fmt::Display>(what: &str, r: Result<(), E>) {
    if let Err(e) = r {
        tracing::warn!("tray {what}: {e}");
    }
}

/// Rewritten at each launch. Without it the tray still runs, unlogged.
fn log_to(state: &Path) {
    let Ok(file) =
        std::fs::create_dir_all(state).and_then(|()| File::create(state.join("desktop.log")))
    else {
        return;
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(Mutex::new(file))
        .init();
}

fn error(message: &str) {
    dialog::message(message, MessageBoxIcon::Error);
}

fn fatal(message: &str) -> ! {
    tracing::error!("{message}");
    error(message);
    std::process::exit(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ftsync_desktop::view::IconKind;

    #[test]
    fn address_default_is_never_empty() {
        assert_eq!(address_default(None), "https://");
        assert_eq!(address_default(Some("")), "https://");
        assert_eq!(
            address_default(Some("https://freetube.example.com")),
            "https://freetube.example.com"
        );
        // Submitted as is, it is refused like any invalid address, so the prompt comes back.
        assert!(check_url(&address_default(None)).is_err());
    }

    #[test]
    fn menu_ids_lead_back_to_their_action() {
        let update = Action::OpenUpdate("u".into());
        let v = TrayView {
            icon: IconKind::Ok,
            tooltip: String::new(),
            status: String::new(),
            last_sync: String::new(),
            items: vec![("a".into(), update.clone()), ("q".into(), Action::Quit)],
            autostart: Some(true),
        };
        for a in [update, Action::Quit, Action::ToggleAutostart] {
            assert_eq!(action(&v, &id(&a)), Some(a));
        }
        assert_eq!(action(&v, &id(&Action::SyncNow)), None);
        assert_eq!(action(&v, &id(&Action::OpenUpdate("v".into()))), None);
    }
}
