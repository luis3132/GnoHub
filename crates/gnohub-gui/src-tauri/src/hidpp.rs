//! Avisos en tiempo real de los ratones Logitech (HID++ 2.0).
//!
//! ratbagd lee el ratón una vez y no se entera de lo que cambia después con los
//! botones del propio ratón (nivel de DPI, perfil interno). El ratón sí lo
//! notifica por su nodo `hidraw`: aquí se escucha, se pone al día a ratbagd y se
//! avisa a la interfaz.
//!
//! Solo se envían consultas; las escrituras siguen pasando por ratbagd.

use std::collections::HashMap;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::ratbag;

const SHORT: u8 = 0x10;
const LONG: u8 = 0x11;
/// Función «perfiles en memoria»: la que notifica DPI y perfil.
const ONBOARD_PROFILES: u16 = 0x8100;
const GET_CURRENT_PROFILE: u8 = 0x40;
const GET_CURRENT_DPI_INDEX: u8 = 0xb0;
const EVENT_PROFILE: u8 = 0x00;
const EVENT_DPI: u8 = 0x10;
/// Marca nuestras peticiones para distinguir sus respuestas de las de ratbagd.
/// Las notificaciones del ratón llevan un 0.
const SOFTWARE_ID: u8 = 0x0c;
const REPLY_TIMEOUT: Duration = Duration::from_millis(800);
const O_NONBLOCK: i32 = 0o4000;

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchStatus {
    Watching,
    /// Falta permiso para leer el nodo `hidraw`.
    NoAccess,
    /// No es un Logitech con HID++, o no tiene perfiles en memoria.
    Unsupported,
}

#[derive(Clone, Serialize)]
struct Changed {
    vendor: u16,
    product: u16,
}

type Watchers = HashMap<(u16, u16), JoinHandle<()>>;
static WATCHERS: LazyLock<Mutex<Watchers>> = LazyLock::new(Default::default);

/// `HID_ID=0003:0000046D:0000C092` → (0x046d, 0xc092).
fn parse_hid_id(uevent: &str) -> Option<(u16, u16)> {
    let id = uevent.lines().find_map(|l| l.strip_prefix("HID_ID="))?;
    let mut parts = id.split(':').skip(1);
    let mut next = || u32::from_str_radix(parts.next()?, 16).ok()?.try_into().ok();
    Some((next()?, next()?))
}

/// Si el descriptor declara el informe largo de HID++ en una página del fabricante.
fn speaks_hidpp(descriptor: &[u8]) -> bool {
    let has = |bytes: &[u8]| descriptor.windows(bytes.len()).any(|w| w == bytes);
    (has(&[0x06, 0x00, 0xff]) || has(&[0x06, 0x43, 0xff])) && has(&[0x85, LONG])
}

fn find_node(vendor: u16, product: u16) -> Option<PathBuf> {
    if vendor != 0x046d {
        return None;
    }
    std::fs::read_dir("/sys/class/hidraw")
        .ok()?
        .flatten()
        .find(|e| {
            let device = e.path().join("device");
            std::fs::read_to_string(device.join("uevent"))
                .is_ok_and(|u| parse_hid_id(&u) == Some((vendor, product)))
                && std::fs::read(device.join("report_descriptor")).is_ok_and(|d| speaks_hidpp(&d))
        })
        .map(|e| Path::new("/dev").join(e.file_name()))
}

struct Mouse {
    node: AsyncFd<File>,
    /// 0xff en ratones con cable.
    index: u8,
    feature: u8,
}

/// Lo que interesa de un informe del ratón.
#[derive(Debug, PartialEq)]
enum Notice {
    Dpi(u8),
    /// Sector del perfil: 1, 2… en memoria; 0x0101… en ROM.
    Profile(u16),
}

fn parse_notice(report: &[u8], index: u8, feature: u8) -> Option<Notice> {
    let [SHORT | LONG, i, f, address, a, b, ..] = *report else {
        return None;
    };
    if i != index || f != feature {
        return None;
    }
    match address {
        EVENT_DPI => Some(Notice::Dpi(a)),
        EVENT_PROFILE => Some(Notice::Profile(u16::from_be_bytes([a, b]))),
        _ => None,
    }
}

async fn read_report(node: &AsyncFd<File>) -> std::io::Result<Vec<u8>> {
    let mut buf = [0u8; 64];
    let n = node
        .async_io(Interest::READABLE, |mut f| f.read(&mut buf))
        .await?;
    if n == 0 {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok(buf[..n].to_vec())
}

/// Envía una consulta y devuelve los datos de su respuesta.
async fn request(
    node: &AsyncFd<File>,
    index: u8,
    feature: u8,
    function: u8,
    params: [u8; 2],
) -> Option<Vec<u8>> {
    let address = function | SOFTWARE_ID;
    let mut msg = [0u8; 20];
    msg[..6].copy_from_slice(&[LONG, index, feature, address, params[0], params[1]]);
    node.get_ref().write_all(&msg).ok()?;
    tokio::time::timeout(REPLY_TIMEOUT, async {
        loop {
            let r = read_report(node).await.ok()?;
            match r.as_slice() {
                [SHORT | LONG, i, f, a, data @ ..]
                    if *i == index && *f == feature && *a == address =>
                {
                    return Some(data.to_vec());
                }
                // Error (0x8f en HID++ 1.0, 0xff en 2.0) a esta misma petición.
                [_, i, 0x8f | 0xff, f, a, ..] if *i == index && *f == feature && *a == address => {
                    return None;
                }
                _ => {}
            }
        }
    })
    .await
    .ok()?
}

impl Mouse {
    async fn open(file: File) -> Option<Self> {
        let node = AsyncFd::new(file).ok()?;
        let [hi, lo] = ONBOARD_PROFILES.to_be_bytes();
        for index in [0xff, 0x00, 0x01] {
            // Función raíz (0): en qué índice está cada función del ratón.
            if let Some(reply) = request(&node, index, 0, 0, [hi, lo]).await
                && let Some(&feature) = reply.first().filter(|f| **f != 0)
            {
                return Some(Self {
                    node,
                    index,
                    feature,
                });
            }
        }
        None
    }

    async fn get(&self, function: u8) -> Option<Vec<u8>> {
        request(&self.node, self.index, self.feature, function, [0, 0]).await
    }

    /// Perfil y nivel de DPI que el ratón usa ahora.
    async fn current(&self) -> (Option<u16>, Option<u8>) {
        let profile = self
            .get(GET_CURRENT_PROFILE)
            .await
            .and_then(|d| Some(u16::from_be_bytes([*d.first()?, *d.get(1)?])));
        let dpi = self
            .get(GET_CURRENT_DPI_INDEX)
            .await
            .and_then(|d| d.first().copied());
        (profile, dpi)
    }
}

/// Pasa a ratbagd el estado real del ratón y avisa a la interfaz.
async fn sync(app: &AppHandle, vendor: u16, product: u16, profile: Option<u16>, dpi: Option<u8>) {
    match ratbag::sync_active(vendor, product, profile, dpi).await {
        Ok(()) => {
            let _ = app.emit("gnohub-hardware-changed", Changed { vendor, product });
        }
        Err(e) => eprintln!("no se pudo sincronizar ratbagd: {e}"),
    }
}

async fn listen(app: AppHandle, vendor: u16, product: u16, mouse: Mouse) {
    let (profile, dpi) = mouse.current().await;
    sync(&app, vendor, product, profile, dpi).await;
    // Termina al desconectar el ratón; se reanuda al volver a cargar el dispositivo.
    while let Ok(report) = read_report(&mouse.node).await {
        match parse_notice(&report, mouse.index, mouse.feature) {
            Some(Notice::Dpi(level)) => sync(&app, vendor, product, None, Some(level)).await,
            Some(Notice::Profile(_)) => {
                let (profile, dpi) = mouse.current().await;
                sync(&app, vendor, product, profile, dpi).await;
            }
            None => {}
        }
    }
}

/// Empieza a escuchar un ratón, si no se le escuchaba ya.
#[tauri::command]
pub async fn hardware_watch(app: AppHandle, vendor: u16, product: u16) -> WatchStatus {
    let mut watchers = WATCHERS.lock().await;
    if watchers
        .get(&(vendor, product))
        .is_some_and(|w| !w.is_finished())
    {
        return WatchStatus::Watching;
    }
    let Some(path) = find_node(vendor, product) else {
        return WatchStatus::Unsupported;
    };
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::PermissionDenied => return WatchStatus::NoAccess,
        Err(_) => return WatchStatus::Unsupported,
    };
    let Some(mouse) = Mouse::open(file).await else {
        return WatchStatus::Unsupported;
    };
    let task = tokio::spawn(listen(app, vendor, product, mouse));
    watchers.insert((vendor, product), task);
    WatchStatus::Watching
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_hid_ids() {
        assert_eq!(
            parse_hid_id("DRIVER=hid-generic\nHID_ID=0003:0000046D:0000C092\nHID_NAME=x"),
            Some((0x046d, 0xc092))
        );
        assert_eq!(parse_hid_id("HID_NAME=x"), None);
    }

    #[test]
    fn finds_the_hidpp_interface() {
        // Página 0xff00, informe 0x11.
        assert!(speaks_hidpp(&[0x06, 0x00, 0xff, 0x09, 0x02, 0x85, 0x11]));
        // Un ratón normal (página «escritorio»).
        assert!(!speaks_hidpp(&[0x05, 0x01, 0x09, 0x02, 0xa1, 0x01]));
    }

    #[test]
    fn understands_notifications() {
        let parse = |r: &[u8]| parse_notice(r, 0xff, 0x0d);
        assert_eq!(
            parse(&[0x11, 0xff, 0x0d, 0x10, 3, 0, 0]),
            Some(Notice::Dpi(3))
        );
        assert_eq!(
            parse(&[0x11, 0xff, 0x0d, 0x00, 0, 2, 0]),
            Some(Notice::Profile(2))
        );
        // Respuesta a una petición (lleva id de software), otra función, movimiento.
        assert_eq!(parse(&[0x11, 0xff, 0x0d, 0x1c, 3, 0, 0]), None);
        assert_eq!(parse(&[0x11, 0xff, 0x05, 0x10, 3, 0, 0]), None);
        assert_eq!(parse(&[0x02, 0x00, 0x01, 0x00]), None);
    }
}
