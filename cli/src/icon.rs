//! The icon in the menu bar: what is connected, and other networks.
//!
//! It runs as the logged-in user and only talks to the service, like the
//! commands do. Whatever takes time happens on threads. A timer brings the
//! results to the menu, since only the main thread may touch it.

use std::cell::{Cell, RefCell};
use std::process::{Command, ExitCode};
use std::ptr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, sleep};
use std::time::Duration;

use ar9271_core::rx::readable;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSApplication,
    NSApplicationActivationPolicy, NSControlStateValueOn, NSImage, NSMenu, NSMenuDelegate,
    NSMenuItem, NSSecureTextField, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::{
    NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize, NSString, NSTimer,
};

use zeroize::Zeroizing;

use crate::connect::OPEN_WARNING;
use crate::control::{self, Nearby};
use crate::secret::{Kinds, Lock, PASSWORD_LEN, Secret};
use crate::service::PROGRAM;

const POLL: Duration = Duration::from_secs(3);
/// How soon results show.
const REFRESH_SECONDS: f64 = 0.5;
const ON: &str = "antenna.radiowaves.left.and.right";
const OFF: &str = "antenna.radiowaves.left.and.right.slash";
/// Opens the main menu there. Not through the link, which others than root
/// may be able to replace.
const TERMINAL: [&str; 3] = ["-a", "Terminal", PROGRAM];

/// A build for screenshots: the menu opens by itself, with made-up networks.
const DEMO: bool = option_env!("AR9271_DEMO").is_some();

enum Job {
    Look,
    Known(Vec<u8>),
    New(Vec<u8>, Lock),
    Leave,
}

enum News {
    /// The service's status line.
    State(String),
    Networks(Vec<Nearby>),
    Done,
    Problem(String),
}

#[derive(Clone, Default, PartialEq)]
struct View {
    state: String,
    networks: Vec<Nearby>,
    /// What a thread is busy with.
    busy: Option<&'static str>,
}

struct Ivars {
    item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    jobs: Sender<Job>,
    news: Receiver<News>,
    view: RefCell<View>,
    drawn: RefCell<Option<View>>,
    /// The menu is on the screen.
    open: Cell<bool>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and `Icon` does not
    // implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    struct Icon;

    impl Icon {
        #[unsafe(method(refresh:))]
        fn refresh(&self, _timer: &AnyObject) {
            self.take_news();
        }

        #[unsafe(method(open:))]
        fn open(&self, _sender: Option<&AnyObject>) {
            if !self.ivars().open.get()
                && let Some(button) = self.ivars().item.button(self.mtm())
            {
                // SAFETY: no sender is needed.
                unsafe { button.performClick(None) };
            }
        }

        #[unsafe(method(look:))]
        fn look(&self, _sender: &AnyObject) {
            self.start(Job::Look, "Ağlar aranıyor…");
        }

        #[unsafe(method(join:))]
        fn join(&self, sender: &NSMenuItem) {
            let network = usize::try_from(sender.tag())
                .ok()
                .and_then(|at| self.ivars().view.borrow().networks.get(at).cloned());
            let Some(network) = network else { return };
            let job = if network.known {
                Job::Known(network.ssid)
            } else if network.kinds.open {
                if !self.accept_open(&readable(&network.ssid)) {
                    return;
                }
                Job::New(network.ssid, Lock::Open)
            } else {
                match self.ask_password(&readable(&network.ssid)) {
                    Some(password) => {
                        let lock = Lock::new(network.kinds.wpa3, &password, &network.ssid);
                        Job::New(network.ssid, lock)
                    }
                    None => return,
                }
            };
            self.start(job, "Bağlanılıyor…");
        }

        #[unsafe(method(leave:))]
        fn leave(&self, _sender: &AnyObject) {
            self.start(Job::Leave, "Bağlantı kesiliyor…");
        }

        #[unsafe(method(terminal:))]
        fn terminal(&self, _sender: &AnyObject) {
            let opened = Command::new("/usr/bin/open").args(TERMINAL).status();
            if !opened.is_ok_and(|s| s.success()) {
                self.tell("Terminal açılamadı.");
            }
        }

        #[unsafe(method(quit:))]
        fn quit(&self, _sender: &AnyObject) {
            NSApplication::sharedApplication(self.mtm()).terminate(None);
        }
    }

    unsafe impl NSObjectProtocol for Icon {}

    unsafe impl NSMenuDelegate for Icon {
        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, _menu: &NSMenu) {
            self.ivars().open.set(true);
        }

        #[unsafe(method(menuDidClose:))]
        fn menu_did_close(&self, _menu: &NSMenu) {
            self.ivars().open.set(false);
        }
    }
);

impl Icon {
    fn new(mtm: MainThreadMarker, ivars: Ivars) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: the signature of NSObject's `init` is correct.
        unsafe { msg_send![super(this), init] }
    }

    fn start(&self, job: Job, what: &'static str) {
        if self.ivars().jobs.send(job).is_ok() {
            self.ivars().view.borrow_mut().busy = Some(what);
            self.draw();
        }
    }

    fn take_news(&self) {
        let mut problem = None;
        let mut open = false;
        let mut any = false;
        for news in self.ivars().news.try_iter() {
            any = true;
            let mut view = self.ivars().view.borrow_mut();
            match news {
                News::State(state) => view.state = state,
                News::Networks(networks) => {
                    view.networks = networks;
                    view.busy = None;
                    open = true;
                }
                News::Done => view.busy = None,
                News::Problem(text) => {
                    view.busy = None;
                    problem = Some(text);
                }
            }
        }
        if any {
            self.draw();
        }
        if let Some(text) = problem {
            self.ivars().menu.cancelTracking();
            self.tell(&text);
        } else if open {
            // The menu closed when the search was chosen. Opening it lasts
            // until it closes again, which would hold the timer up here.
            let nothing = ptr::null::<AnyObject>();
            // SAFETY: the method exists and takes an optional object.
            let _: () = unsafe {
                msg_send![self, performSelector: sel!(open:), withObject: nothing, afterDelay: 0.0f64]
            };
        }
    }

    fn draw(&self) {
        let view = self.ivars().view.borrow();
        // The menu may be open, so leave it alone if nothing changed.
        if self.ivars().drawn.replace(Some(view.clone())).as_ref() == Some(&*view) {
            return;
        }
        let connected = is_connected(&view.state);
        if let Some(button) = self.ivars().item.button(self.mtm()) {
            let name = NSString::from_str(if connected { ON } else { OFF });
            let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &name,
                Some(&NSString::from_str("ar9271")),
            );
            if image.is_none() {
                button.setTitle(&NSString::from_str("ar9271"));
            }
            button.setImage(image.as_deref());
        }

        let menu = &self.ivars().menu;
        menu.removeAllItems();
        self.add(view.busy.unwrap_or(headline(&view.state)), None);
        if !view.networks.is_empty() {
            menu.addItem(&NSMenuItem::separatorItem(self.mtm()));
        }
        for (at, network) in view.networks.iter().enumerate() {
            let action = (network.usable && view.busy.is_none()).then_some(sel!(join:));
            let item = self.add(&entry(network), action);
            item.setTag(at as isize);
            if connected && is_joined(&view.state, network) {
                item.setState(NSControlStateValueOn);
            }
        }
        menu.addItem(&NSMenuItem::separatorItem(self.mtm()));
        let idle = |action| view.busy.is_none().then_some(action);
        self.add("Ağları tara", idle(sel!(look:)));
        if connected {
            self.add("Bağlantıyı kes", idle(sel!(leave:)));
        }
        menu.addItem(&NSMenuItem::separatorItem(self.mtm()));
        self.add("Güncelleme ve ayarlar…", Some(sel!(terminal:)));
        self.add("Simgeyi kapat", Some(sel!(quit:)));
    }

    /// Without an action it is only text.
    fn add(&self, title: &str, action: Option<objc2::runtime::Sel>) -> Retained<NSMenuItem> {
        // SAFETY: the actions are methods of this class that take a sender.
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(self.mtm()),
                &NSString::from_str(title),
                action,
                &NSString::new(),
            )
        };
        item.setEnabled(action.is_some());
        // SAFETY: this object has these methods, and lives as long as the
        // program.
        unsafe { item.setTarget(Some(self)) };
        self.ivars().menu.addItem(&item);
        item
    }

    fn alert(&self, title: &str, text: &str) -> Retained<NSAlert> {
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(text));
        // Otherwise it opens behind other windows.
        #[allow(deprecated)]
        NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
        alert
    }

    fn tell(&self, text: &str) {
        self.alert("ar9271", text).runModal();
    }

    fn accept_open(&self, name: &str) -> bool {
        let alert = self.alert(&format!("“{name}” şifresiz bir ağ"), OPEN_WARNING);
        // The first one answers to the Return key.
        alert.addButtonWithTitle(&NSString::from_str("Vazgeç"));
        alert.addButtonWithTitle(&NSString::from_str("Yine de bağlan"));
        alert.runModal() == NSAlertSecondButtonReturn
    }

    fn ask_password(&self, name: &str) -> Option<Zeroizing<String>> {
        loop {
            let alert = self.alert(
                &format!("“{name}” ağının parolası"),
                "Wi-Fi parolası 8 ile 63 karakter arasında olur.",
            );
            let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(260.0, 24.0));
            let field =
                NSSecureTextField::initWithFrame(NSSecureTextField::alloc(self.mtm()), frame);
            alert.setAccessoryView(Some(&field));
            alert.addButtonWithTitle(&NSString::from_str("Bağlan"));
            alert.addButtonWithTitle(&NSString::from_str("Vazgeç"));
            alert.window().setInitialFirstResponder(Some(&field));
            if alert.runModal() != NSAlertFirstButtonReturn {
                return None;
            }
            let password = Zeroizing::new(field.stringValue().to_string());
            if PASSWORD_LEN.contains(&password.len()) {
                return Some(password);
            }
        }
    }
}

fn is_connected(state: &str) -> bool {
    state.starts_with("BAĞLI:")
}

/// The service's answers also tell which command helps.
fn headline(state: &str) -> &str {
    let end = state.find(". Bağlanmak için").unwrap_or(state.len());
    if state.is_empty() {
        "Durum öğreniliyor…"
    } else {
        &state[..end]
    }
}

fn is_joined(state: &str, network: &Nearby) -> bool {
    if network.kinds.open && !network.known {
        // Perhaps only the name is the same.
        return false;
    }
    let rest = state.strip_prefix("BAĞLI: ").unwrap_or_default();
    rest.strip_prefix(readable(&network.ssid).as_str())
        .is_some_and(|rest| rest.starts_with(", adres "))
}

fn entry(network: &Nearby) -> String {
    let name = readable(&network.ssid);
    let strength = match network.signal_dbm {
        -60.. => "güçlü",
        -75.. => "orta",
        _ => "zayıf",
    };
    let more = match (network.usable, network.known, network.kinds.open) {
        (false, ..) => ", desteklenmiyor",
        (true, true, _) => ", kayıtlı",
        (true, false, true) => ", ŞİFRESİZ",
        (true, false, false) => "",
    };
    format!("{name}  ({strength}{more})")
}

fn state() -> News {
    News::State(control::summary().0.unwrap_or_else(|e| e))
}

fn work(job: Job) -> News {
    let result = match job {
        Job::Look => return control::look().map_or_else(News::Problem, News::Networks),
        Job::Known(ssid) => control::join_known(&ssid),
        Job::New(ssid, lock) => control::join_new(&Secret { lock, ssid }),
        Job::Leave => control::leave(),
    };
    result.map_or_else(News::Problem, |_| News::Done)
}

pub fn run() -> ExitCode {
    let Some(mtm) = MainThreadMarker::new() else {
        return ExitCode::FAILURE;
    };
    let (jobs, to_do) = mpsc::channel();
    let (sender, news) = mpsc::channel();
    if DEMO {
        let sender = sender.clone();
        thread::spawn(move || demo(&sender));
    }
    let worker = sender.clone();
    thread::spawn(move || {
        for job in to_do {
            let result = work(job);
            // The new state first, so that both show at once.
            if worker.send(state()).and(worker.send(result)).is_err() {
                return;
            }
        }
    });
    thread::spawn(move || {
        while DEMO || sender.send(state()).is_ok() {
            sleep(POLL);
        }
    });

    let app = NSApplication::sharedApplication(mtm);
    // No window and no place in the Dock.
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);
    item.setMenu(Some(&menu));
    let icon = Icon::new(
        mtm,
        Ivars {
            item,
            menu,
            jobs,
            news,
            view: RefCell::default(),
            drawn: RefCell::default(),
            open: Cell::default(),
        },
    );
    let delegate = ProtocolObject::from_ref(&*icon);
    icon.ivars().menu.setDelegate(Some(delegate));
    icon.draw();
    // SAFETY: the target has this method, and lives until the program ends.
    let timer = unsafe {
        NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(
            REFRESH_SECONDS,
            &icon,
            sel!(refresh:),
            None,
            true,
        )
    };
    // Also while the menu is open.
    // SAFETY: the mode is a constant of the system.
    unsafe { NSRunLoop::currentRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes) };
    app.run();
    ExitCode::SUCCESS
}

fn demo(news: &Sender<News>) {
    let network = |name: &str, signal_dbm, usable, known, open: bool| Nearby {
        signal_dbm,
        channel: 1,
        usable,
        known,
        kinds: Kinds {
            open,
            wpa2: !open,
            wpa3: false,
        },
        ssid: name.into(),
    };
    let networks = vec![
        network("Ev", -45, true, true, false),
        network("Kafe", -70, true, false, true),
        network("Ofis", -82, false, false, false),
    ];
    let _ = news.send(News::Networks(networks));
    // By then the menu is open, and has to follow.
    sleep(POLL);
    let _ = news.send(News::State("BAĞLI: Ev, adres 192.0.2.7".into()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn network(ssid: &[u8], signal_dbm: i8, known: bool) -> Nearby {
        Nearby {
            signal_dbm,
            channel: 11,
            usable: true,
            known,
            kinds: Kinds::default(),
            ssid: ssid.to_vec(),
        }
    }

    #[test]
    fn texts() {
        let state = "BAĞLI: home, adres 192.0.2.7";
        assert!(is_connected(state) && !is_connected("BAĞLI DEĞİL: x"));
        assert!(is_joined(state, &network(b"home", -40, true)));
        assert!(!is_joined(state, &network(b"hom", -40, true)));
        assert!(!is_joined(state, &network(b"home2", -40, true)));
        let left = "BAĞLI DEĞİL: bağlantı kesildi. Bağlanmak için: ar9271 connect";
        assert_eq!(headline(left), "BAĞLI DEĞİL: bağlantı kesildi");
        assert_eq!(headline(state), state);
        assert_eq!(entry(&network(b"a", -60, true)), "a  (güçlü, kayıtlı)");
        assert_eq!(entry(&network(b"a", -61, false)), "a  (orta)");
        assert_eq!(entry(&network(b"a", -90, false)), "a  (zayıf)");
    }
}
