//! Pure-Rust X11 / XWayland clipboard monitor and owner via `x11rb` + `XFixes`.
//! Enables bidirectional clipboard sync on pure X11 desktops and on Ubuntu GNOME Wayland
//! (via Mutter's XWayland clipboard bridge) with zero C/GTK dependencies.
use crate::native_clipboard::{MAX_CLIPBOARD_BYTES, SelectionData, select_image_mime};
use anyhow::{Context, Result, bail};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use x11rb::{
    CURRENT_TIME, NONE,
    connection::{Connection, RequestConnection},
    protocol::{
        Event,
        xfixes::{ConnectionExt as _, SelectionEventMask},
        xproto::{
            Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Property,
            SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent, Window,
            WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

const READ_TIMEOUT: Duration = Duration::from_millis(1500);
const PLAIN_MIMES: &[&str] = &[
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "TEXT",
    "STRING",
];

enum X11Cmd {
    Write(SelectionData),
    Stop,
}

#[derive(Clone)]
pub(crate) struct X11Handle {
    cmds: Arc<Mutex<VecDeque<X11Cmd>>>,
    wake_tx: Arc<OwnedFd>,
}

impl X11Handle {
    fn push(&self, cmd: X11Cmd) {
        self.cmds.lock().unwrap().push_back(cmd);
        let b = [1u8];
        let _ = unsafe { libc::write(self.wake_tx.as_raw_fd(), b.as_ptr().cast(), 1) };
    }
    pub(crate) fn write(&self, data: SelectionData) {
        self.push(X11Cmd::Write(data));
    }
    pub(crate) fn stop(&self) {
        self.push(X11Cmd::Stop);
    }
}

struct Atoms {
    clipboard: Atom,
    targets: Atom,
    timestamp: Atom,
    incr: Atom,
    utf8_string: Atom,
    string: Atom,
    text_plain: Atom,
    prop: Atom,
}

impl Atoms {
    fn intern(conn: &RustConnection) -> Result<Self> {
        let a = |n: &[u8]| Ok::<_, anyhow::Error>(conn.intern_atom(false, n)?.reply()?.atom);
        Ok(Self {
            clipboard: a(b"CLIPBOARD")?,
            targets: a(b"TARGETS")?,
            timestamp: a(b"TIMESTAMP")?,
            incr: a(b"INCR")?,
            utf8_string: a(b"UTF8_STRING")?,
            string: a(b"STRING")?,
            text_plain: a(b"text/plain")?,
            prop: a(b"HYPERCLIX_CLIPBOARD_PROP")?,
        })
    }
}

fn create_wake_pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error()).context("failed to create X11 wake pipe");
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn poll_fds(x11_fd: i32, wake_fd: i32, timeout_ms: i32) -> Result<()> {
    let mut pfds = [
        libc::pollfd {
            fd: x11_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
        if rc >= 0 {
            if pfds[1].revents & libc::POLLIN != 0 {
                let mut buf = [0u8; 64];
                while unsafe { libc::read(wake_fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
            }
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err).context("X11 clipboard event poll failed");
        }
    }
}

pub(crate) fn probe_available() -> Result<String> {
    if std::env::var_os("DISPLAY").is_none() {
        bail!("DISPLAY not set; X11/XWayland unavailable");
    }
    let (conn, _) =
        RustConnection::connect(None).context("failed to connect to X11/XWayland DISPLAY")?;
    conn.xfixes_query_version(5, 0)
        .context("XFixes extension request failed")?
        .reply()
        .context("XFixes extension unavailable")?;
    Ok(if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        "XWayland / X11 (XFixes)".into()
    } else {
        "X11 (XFixes)".into()
    })
}

pub(crate) async fn start() -> Result<(
    X11Handle,
    mpsc::Receiver<SelectionData>,
    JoinHandle<Result<()>>,
)> {
    let (events, receive) = mpsc::channel(8);
    let (ready, started) = oneshot::channel();
    let task = tokio::task::spawn_blocking(move || run_x11_loop(events, ready));
    let handle = started
        .await
        .context("X11 clipboard monitor startup interrupted")??;
    Ok((handle, receive, task))
}

struct X11State {
    conn: RustConnection,
    win: Window,
    atoms: Atoms,
    atom_names: HashMap<Atom, String>,
    owned: Option<SelectionData>,
    owned_atoms: BTreeMap<Atom, String>,
}

impl X11State {
    fn atom_name(&mut self, atom: Atom) -> Option<String> {
        if let Some(name) = self.atom_names.get(&atom) {
            return Some(name.clone());
        }
        let name =
            String::from_utf8(self.conn.get_atom_name(atom).ok()?.reply().ok()?.name).ok()?;
        self.atom_names.insert(atom, name.clone());
        Some(name)
    }

    fn set_owned(&mut self, data: SelectionData) -> Result<()> {
        let mut atom_map = BTreeMap::new();
        for mime in data.0.keys() {
            if let Ok(c) = self.conn.intern_atom(false, mime.as_bytes())
                && let Ok(r) = c.reply()
            {
                atom_map.insert(r.atom, mime.clone());
            }
        }
        if data.0.contains_key("text/plain;charset=utf-8") {
            for a in [
                self.atoms.utf8_string,
                self.atoms.text_plain,
                self.atoms.string,
            ] {
                atom_map
                    .entry(a)
                    .or_insert_with(|| "text/plain;charset=utf-8".into());
            }
        }
        self.owned = Some(data);
        self.owned_atoms = atom_map;
        self.conn
            .set_selection_owner(self.win, self.atoms.clipboard, CURRENT_TIME)?;
        self.conn.flush()?;
        Ok(())
    }

    fn handle_selection_request(&self, req: &SelectionRequestEvent) {
        let prop = if req.property == NONE {
            req.target
        } else {
            req.property
        };
        let mut reply_prop = NONE;
        if req.selection == self.atoms.clipboard
            && let Some(owned) = &self.owned
        {
            let ok = if req.target == self.atoms.targets {
                let mut list = vec![self.atoms.targets, self.atoms.timestamp];
                list.extend(self.owned_atoms.keys().copied());
                self.conn
                    .change_property32(
                        PropMode::REPLACE,
                        req.requestor,
                        prop,
                        AtomEnum::ATOM,
                        &list,
                    )
                    .is_ok()
            } else if req.target == self.atoms.timestamp {
                self.conn
                    .change_property32(
                        PropMode::REPLACE,
                        req.requestor,
                        prop,
                        AtomEnum::INTEGER,
                        &[CURRENT_TIME],
                    )
                    .is_ok()
            } else if let Some(mime) = self.owned_atoms.get(&req.target)
                && let Some(bytes) = owned.0.get(mime)
            {
                bytes.len() <= self.conn.maximum_request_bytes().saturating_sub(128)
                    && self
                        .conn
                        .change_property8(PropMode::REPLACE, req.requestor, prop, req.target, bytes)
                        .is_ok()
            } else {
                false
            };
            if ok {
                reply_prop = prop;
            }
        }
        let _ = self.conn.send_event(
            false,
            req.requestor,
            EventMask::NO_EVENT,
            SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: req.time,
                requestor: req.requestor,
                selection: req.selection,
                target: req.target,
                property: reply_prop,
            },
        );
        let _ = self.conn.flush();
    }

    /// Wait for a matching X11 event while still serving incoming `SelectionRequest`s.
    fn wait_event<T>(
        &mut self,
        wake_fd: i32,
        cmds: &Mutex<VecDeque<X11Cmd>>,
        mut pred: impl FnMut(Event) -> Option<T>,
    ) -> Option<T> {
        let deadline = Instant::now() + READ_TIMEOUT;
        let x11_fd = self.conn.stream().as_raw_fd();
        loop {
            while let Some(ev) = self.conn.poll_for_event().ok().flatten() {
                match ev {
                    Event::SelectionRequest(req) => self.handle_selection_request(&req),
                    Event::SelectionClear(_) => {
                        self.owned = None;
                        self.owned_atoms.clear();
                    }
                    other => {
                        if let Some(res) = pred(other) {
                            return Some(res);
                        }
                    }
                }
            }
            if cmds
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, X11Cmd::Stop))
            {
                return None;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return None;
            }
            let _ = poll_fds(x11_fd, wake_fd, rem.as_millis().min(200) as i32);
        }
    }

    fn read_target(
        &mut self,
        target: Atom,
        wake_fd: i32,
        cmds: &Mutex<VecDeque<X11Cmd>>,
    ) -> Option<Vec<u8>> {
        let _ = self.conn.delete_property(self.win, self.atoms.prop);
        self.conn
            .convert_selection(
                self.win,
                self.atoms.clipboard,
                target,
                self.atoms.prop,
                CURRENT_TIME,
            )
            .ok()?;
        self.conn.flush().ok()?;

        let clip = self.atoms.clipboard;
        let prop = self.wait_event(wake_fd, cmds, |ev| match ev {
            Event::SelectionNotify(sn) if sn.selection == clip && sn.target == target => {
                Some(sn.property)
            }
            _ => None,
        })?;
        if prop == NONE {
            return None;
        }
        let reply = self
            .conn
            .get_property(
                true,
                self.win,
                prop,
                AtomEnum::ANY,
                0,
                (MAX_CLIPBOARD_BYTES / 4) as u32,
            )
            .ok()?
            .reply()
            .ok()?;
        if reply.type_ != self.atoms.incr {
            return (reply.value.len() <= MAX_CLIPBOARD_BYTES).then_some(reply.value);
        }
        // Incremental transfer (`INCR`): collect chunks until an empty property arrives.
        let mut out = Vec::new();
        let (win, p) = (self.win, self.atoms.prop);
        loop {
            self.wait_event(wake_fd, cmds, |ev| match ev {
                Event::PropertyNotify(pn)
                    if pn.window == win && pn.atom == p && pn.state == Property::NEW_VALUE =>
                {
                    Some(())
                }
                _ => None,
            })?;
            let chunk = self
                .conn
                .get_property(
                    true,
                    win,
                    p,
                    AtomEnum::ANY,
                    0,
                    (MAX_CLIPBOARD_BYTES / 4) as u32,
                )
                .ok()?
                .reply()
                .ok()?
                .value;
            if chunk.is_empty() {
                return Some(out);
            }
            if out.len().saturating_add(chunk.len()) > MAX_CLIPBOARD_BYTES {
                return None;
            }
            out.extend_from_slice(&chunk);
        }
    }

    fn read_selection(
        &mut self,
        wake_fd: i32,
        cmds: &Mutex<VecDeque<X11Cmd>>,
    ) -> Option<SelectionData> {
        let raw_targets = self.read_target(self.atoms.targets, wake_fd, cmds)?;
        let offered: Vec<(Atom, String)> = raw_targets
            .as_chunks::<4>()
            .0
            .iter()
            .filter_map(|&c| {
                let atom = u32::from_ne_bytes(c);
                Some((atom, self.atom_name(atom)?))
            })
            .collect();
        let names: Vec<String> = offered.iter().map(|(_, n)| n.clone()).collect();
        let plain = PLAIN_MIMES
            .iter()
            .copied()
            .find(|m| names.iter().any(|o| o == m));
        let image = select_image_mime(&names).map(str::to_owned);

        let mut data = SelectionData::default();
        for (atom, name) in offered {
            let wanted = Some(name.as_str()) == plain
                || name == "text/html"
                || name == "text/uri-list"
                || name == "x-special/gnome-copied-files"
                || image.as_deref() == Some(name.as_str());
            if wanted && let Some(bytes) = self.read_target(atom, wake_fd, cmds) {
                let key = if Some(name.as_str()) == plain {
                    "text/plain;charset=utf-8".to_owned()
                } else {
                    name
                };
                data.0.insert(key, bytes);
            }
        }
        (!data.0.is_empty()).then_some(data)
    }
}

fn run_x11_loop(
    events: mpsc::Sender<SelectionData>,
    ready: oneshot::Sender<Result<X11Handle>>,
) -> Result<()> {
    let init = (|| -> Result<(X11State, OwnedFd, X11Handle)> {
        if std::env::var_os("DISPLAY").is_none() {
            bail!("DISPLAY not set; X11/XWayland unavailable");
        }
        let (conn, screen_num) =
            RustConnection::connect(None).context("failed to connect to X11/XWayland DISPLAY")?;
        conn.xfixes_query_version(5, 0)
            .context("XFixes extension request failed")?
            .reply()
            .context("XFixes extension unavailable")?;
        let atoms = Atoms::intern(&conn)?;
        let root = conn.setup().roots[screen_num].root;
        let win = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        conn.xfixes_select_selection_input(
            win,
            atoms.clipboard,
            SelectionEventMask::SET_SELECTION_OWNER,
        )?;
        conn.flush()?;
        let (wake_rx, wake_tx) = create_wake_pipe()?;
        let handle = X11Handle {
            cmds: Arc::new(Mutex::new(VecDeque::new())),
            wake_tx: Arc::new(wake_tx),
        };
        let state = X11State {
            conn,
            win,
            atoms,
            atom_names: HashMap::new(),
            owned: None,
            owned_atoms: BTreeMap::new(),
        };
        Ok((state, wake_rx, handle))
    })();

    let (mut state, wake_rx, handle) = match init {
        Ok(v) => v,
        Err(err) => {
            let _ = ready.send(Err(err));
            return Ok(());
        }
    };
    let cmds = handle.cmds.clone();
    if ready.send(Ok(handle)).is_err() {
        return Ok(());
    }

    let x11_fd = state.conn.stream().as_raw_fd();
    let wake_fd = wake_rx.as_raw_fd();
    loop {
        while let Some(cmd) = cmds.lock().unwrap().pop_front() {
            match cmd {
                X11Cmd::Stop => return Ok(()),
                X11Cmd::Write(data) => {
                    if let Err(err) = state.set_owned(data) {
                        tracing::warn!("[hyperclixd] X11 clipboard write failed: {err:#}");
                    }
                }
            }
        }
        let mut selection_changed = false;
        while let Some(ev) = state
            .conn
            .poll_for_event()
            .context("failed to read X11 clipboard event")?
        {
            match ev {
                Event::SelectionRequest(req) => state.handle_selection_request(&req),
                Event::SelectionClear(_) => {
                    state.owned = None;
                    state.owned_atoms.clear();
                }
                Event::XfixesSelectionNotify(ev) if ev.owner != state.win && ev.owner != NONE => {
                    selection_changed = true;
                }
                _ => {}
            }
        }
        if selection_changed
            && let Some(data) = state.read_selection(wake_fd, &cmds)
            && events.blocking_send(data).is_err()
        {
            break;
        }
        poll_fds(x11_fd, wake_fd, -1)?;
    }
    Ok(())
}
