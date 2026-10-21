//! The desktop's file chooser portal (org.freedesktop.portal.FileChooser),
//! served next to the settings portal. Folder pickers open Android's picker
//! (ACTION_OPEN_DOCUMENT_TREE, see FolderPickerActivity), whose answer the
//! app maps to a path in the chroot. Everything else (opening and saving
//! files) goes to the chroot's xdg-desktop-portal-gtk, as the real portal
//! frontend would do, so those keep GTK's dialog.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};

use zbus::message::Header;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use crate::host::Host;

const GTK: &str = "org.freedesktop.impl.portal.desktop.gtk";
const IMPL_PATH: &str = "/org/freedesktop/portal/desktop";
const IMPL_IFACE: &str = "org.freedesktop.impl.portal.FileChooser";

/// Request.Response codes.
const SUCCESS: u32 = 0;
const CANCELLED: u32 = 1;
const FAILED: u32 = 2;

type Results = HashMap<String, OwnedValue>;

/// Folder picks waiting for Android, by id. A Request.Close drops the
/// sender, so the request ends without a response.
fn pending() -> &'static Mutex<HashMap<i32, mpsc::Sender<Option<String>>>> {
    static PENDING: OnceLock<Mutex<HashMap<i32, mpsc::Sender<Option<String>>>>> = OnceLock::new();
    PENDING.get_or_init(Default::default)
}

/// Called from JNI with the chroot path of the picked folder, or `None`
/// if the user cancelled.
pub fn folder_picked(id: i32, path: Option<String>) {
    if let Some(tx) = pending().lock().unwrap_or_else(|e| e.into_inner()).remove(&id) {
        let _ = tx.send(path);
    }
}

pub struct FileChooser {
    pub host: Arc<Host>,
}

/// org.freedesktop.portal.Request for one call: Close cancels it.
enum Request {
    /// A folder pick waiting for Android, by id.
    Folder(i32),
    /// A call forwarded to xdg-desktop-portal-gtk, which serves its own
    /// Request at the same path.
    Forwarded,
}

#[zbus::interface(name = "org.freedesktop.portal.Request")]
impl Request {
    async fn close(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        #[zbus(header)] hdr: Header<'_>,
    ) {
        let Some(path) = hdr.path() else { return };
        match self {
            Request::Folder(id) => drop(pending().lock().unwrap_or_else(|e| e.into_inner()).remove(id)),
            // Async: this runs on the connection's executor, which must keep
            // going to receive the reply.
            Request::Forwarded => {
                let close = conn.call_method(Some(GTK), path, Some("org.freedesktop.impl.portal.Request"), "Close", &());
                if let Err(e) = close.await {
                    log::warn!("file chooser: closing the {GTK} request failed: {e}");
                }
            }
        }
        let _ = server.remove::<Request, _>(path).await;
    }
}

/// The request's object path, as the spec defines it so clients can
/// subscribe to Response before calling: the sender's unique name without
/// the colon, dots as underscores, and the caller's handle_token.
fn request_path(sender: &str, options: &Results) -> zbus::fdo::Result<OwnedObjectPath> {
    static NEXT: AtomicI32 = AtomicI32::new(0);
    let sender = sender.trim_start_matches(':').replace('.', "_");
    let token = options
        .get("handle_token")
        .and_then(|v| <&str>::try_from(&**v).ok())
        .map(str::to_string)
        .filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or_else(|| format!("awb{}", NEXT.fetch_add(1, Ordering::Relaxed)));
    OwnedObjectPath::try_from(format!("/org/freedesktop/portal/desktop/request/{sender}/{token}"))
        .map_err(|e| zbus::fdo::Error::InvalidArgs(e.to_string()))
}

/// A `file://` URI for an absolute path.
fn file_uri(path: &str) -> String {
    let mut uri = String::from("file://");
    for &b in path.as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

/// The `ay` path option (NUL-terminated bytes) as a string.
fn byte_path(options: &Results, key: &str) -> Option<String> {
    let bytes: Vec<u8> = options.get(key)?.try_clone().ok()?.try_into().ok()?;
    let s = String::from_utf8(bytes).ok()?;
    Some(s.trim_end_matches('\0').to_string()).filter(|s| !s.is_empty())
}

/// Asks Android for a folder; blocks until it answers.
fn pick_folder(host: &Host, id: i32, rx: mpsc::Receiver<Option<String>>, title: &str, options: &Results) -> Option<(u32, Results)> {
    let initial = byte_path(options, "current_folder").unwrap_or_default();
    host.pick_folder(id, title, &initial);
    match rx.recv() {
        Err(_) => None, // closed by the client
        Ok(None) => Some((CANCELLED, Results::new())),
        Ok(Some(path)) => {
            log::info!("file chooser: picked folder {path}");
            let uris = Value::from(vec![file_uri(&path)]);
            Some((SUCCESS, HashMap::from([("uris".to_string(), OwnedValue::try_from(uris).ok()?)])))
        }
    }
}

/// Hands the call to xdg-desktop-portal-gtk (bus-activated) and waits for
/// the user. Our request path doubles as the backend's handle, which is
/// where it serves its own Request for Close.
fn forward(conn: &zbus::blocking::Connection, method: &str, handle: &ObjectPath, title: &str, options: Results) -> (u32, Results) {
    // No app id (we aren't sandboxed) and no parent: we don't export
    // windows to other clients (xdg-foreign).
    let r = conn
        .call_method(Some(GTK), IMPL_PATH, Some(IMPL_IFACE), method, &(handle, "", "", title, options))
        .and_then(|reply| reply.body().deserialize::<(u32, Results)>());
    r.unwrap_or_else(|e| {
        log::warn!("file chooser: {method} via {GTK} failed: {e}");
        (FAILED, Results::new())
    })
}

impl FileChooser {
    /// Starts a request: serves its Request object, answers with its path
    /// and runs the dialog on a thread of its own until the user is done.
    async fn start(
        &self,
        method: &'static str,
        hdr: Header<'_>,
        conn: &zbus::Connection,
        title: String,
        options: Results,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let sender = hdr.sender().ok_or_else(|| zbus::fdo::Error::Failed("no sender".into()))?.to_string();
        let path = request_path(&sender, &options)?;
        let folder = method == "OpenFile" && options.get("directory").is_some_and(|v| bool::try_from(&**v).unwrap_or(false));
        log::info!("file chooser: {method}{} from {sender}", if folder { " (folder)" } else { "" });

        let id = {
            static NEXT: AtomicI32 = AtomicI32::new(1);
            NEXT.fetch_add(1, Ordering::Relaxed)
        };
        let blocking = zbus::blocking::Connection::from(conn.clone());
        let request = if folder { Request::Folder(id) } else { Request::Forwarded };
        conn.object_server().at(&path, request).await?;

        let rx = folder.then(|| {
            let (tx, rx) = mpsc::channel();
            pending().lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
            rx
        });
        let host = self.host.clone();
        let (thread_path, thread_sender) = (path.clone(), sender);
        let spawned = std::thread::Builder::new().name("awb-filechooser".into()).spawn(move || {
            let result = match rx {
                Some(rx) => pick_folder(&host, id, rx, &title, &options),
                None => Some(forward(&blocking, method, &thread_path, &title, options)),
            };
            let server = blocking.object_server();
            // Gone already if the client closed it.
            if server.interface::<_, Request>(&thread_path).is_err() {
                return;
            }
            if let Some((code, results)) = result {
                let r = blocking.emit_signal(
                    Some(thread_sender.as_str()),
                    &thread_path,
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(code, results),
                );
                if let Err(e) = r {
                    log::warn!("file chooser: Response failed: {e}");
                }
            }
            let _ = server.remove::<Request, _>(&thread_path);
        });
        if let Err(e) = spawned {
            pending().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            let _ = conn.object_server().remove::<Request, _>(&path).await;
            return Err(zbus::fdo::Error::Failed(e.to_string()));
        }
        Ok(path)
    }
}

#[zbus::interface(name = "org.freedesktop.portal.FileChooser")]
impl FileChooser {
    async fn open_file(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        _parent_window: String,
        title: String,
        options: Results,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        self.start("OpenFile", hdr, conn, title, options).await
    }

    async fn save_file(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        _parent_window: String,
        title: String,
        options: Results,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        self.start("SaveFile", hdr, conn, title, options).await
    }

    async fn save_files(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        _parent_window: String,
        title: String,
        options: Results,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        self.start("SaveFiles", hdr, conn, title, options).await
    }

    /// 4: `directory` (3) and `current_folder` for OpenFile (4).
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        4
    }
}
