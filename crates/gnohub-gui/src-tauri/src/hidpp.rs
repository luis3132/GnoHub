//! Avisos en tiempo real de los ratones Logitech (HID++ 2.0).
//!
//! ratbagd lee el ratón una vez y no se entera de lo que cambia después con los
//! botones del propio ratón (nivel de DPI, perfil interno). El ratón sí lo
//! notifica por su nodo `hidraw`: aquí se escucha, se pone al día a ratbagd y se
//! avisa a la interfaz.
//!
//! También lee y escribe el efecto «ola de colores», que ratbagd no conoce (lo da
//! por apagado). Es la única escritura que no pasa por ratbagd.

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
use rust_i18n::t;

const SHORT: u8 = 0x10;
const LONG: u8 = 0x11;
/// Función «perfiles en memoria»: la que notifica DPI y perfil.
const ONBOARD_PROFILES: u16 = 0x8100;
const GET_INFO: u8 = 0x00;
const SET_CURRENT_PROFILE: u8 = 0x30;
const GET_CURRENT_PROFILE: u8 = 0x40;
const MEMORY_READ: u8 = 0x50;
const MEMORY_WRITE_START: u8 = 0x60;
const MEMORY_WRITE: u8 = 0x70;
const MEMORY_WRITE_END: u8 = 0x80;
const SET_CURRENT_DPI_INDEX: u8 = 0xc0;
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

/// Lo que cabe en un informe largo.
const CHUNK: usize = 16;
/// Primer perfil de fábrica, y desde qué sector son de solo lectura.
const ROM_PROFILE: u16 = 0x0101;
const FIRST_ROM_SECTOR: u16 = 0x0100;
/// Dónde guarda un perfil sus luces: dos LED y sus dos copias alternativas.
const LEDS: usize = 208;
const LED_SIZE: usize = 11;
const LED_COUNT: usize = 4;
const LED_WAVE: u8 = 0x04;
/// Tamaños de sector con el formato de perfil que se conoce.
const SECTOR_SIZES: [usize; 2] = [255, 256];

fn be_bytes(values: &[u16]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

/// CRC-CCITT, el que cierra cada sector.
fn crc(data: &[u8]) -> u16 {
    data.iter().fold(0xffff, |crc, byte| {
        (0..8).fold(crc ^ (u16::from(*byte) << 8), |c, _| {
            if c & 0x8000 == 0 {
                c << 1
            } else {
                (c << 1) ^ 0x1021
            }
        })
    })
}

/// El mismo perfil con todas sus luces en `wave`. `None` si su suma de control no
/// cuadra: no es un perfil que se entienda, y no se debe escribir.
fn with_wave(profile: &[u8], wave: &[u8; LED_SIZE]) -> Option<Vec<u8>> {
    let end = profile.len().checked_sub(2)?;
    if end < LEDS + LED_SIZE * LED_COUNT || crc(&profile[..end]).to_be_bytes() != profile[end..] {
        return None;
    }
    let mut out = profile.to_vec();
    out[LEDS..LEDS + LED_SIZE * LED_COUNT].copy_from_slice(&wave.repeat(LED_COUNT));
    let sum = crc(&out[..end]).to_be_bytes();
    out[end..].copy_from_slice(&sum);
    Some(out)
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
    params: &[u8],
) -> Option<Vec<u8>> {
    let address = function | SOFTWARE_ID;
    let mut msg = [0u8; 20];
    msg[..4].copy_from_slice(&[LONG, index, feature, address]);
    msg[4..4 + params.len()].copy_from_slice(params);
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
            if let Some(reply) = request(&node, index, 0, 0, &[hi, lo]).await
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

    async fn call(&self, function: u8, params: &[u8]) -> Option<Vec<u8>> {
        request(&self.node, self.index, self.feature, function, params).await
    }

    async fn get(&self, function: u8) -> Option<Vec<u8>> {
        self.call(function, &[]).await
    }

    /// 16 bytes de un sector de la memoria del ratón.
    async fn read_chunk(&self, sector: u16, offset: u16) -> Option<Vec<u8>> {
        let mut chunk = self
            .call(MEMORY_READ, &be_bytes(&[sector, offset]))
            .await
            .filter(|d| d.len() >= CHUNK)?;
        chunk.truncate(CHUNK);
        Some(chunk)
    }

    async fn read_sector(&self, sector: u16, size: usize) -> Option<Vec<u8>> {
        let mut data = vec![0; size];
        let mut offset = 0;
        while offset < size {
            // El ratón rechaza leer más allá del final: el último trozo se solapa.
            let start = offset.min(size - CHUNK);
            let chunk = self.read_chunk(sector, start.try_into().ok()?).await?;
            data[start..start + CHUNK].copy_from_slice(&chunk);
            offset += CHUNK;
        }
        Some(data)
    }

    async fn write_sector(&self, sector: u16, data: &[u8]) -> Option<()> {
        let size = data.len().try_into().ok()?;
        self.call(MEMORY_WRITE_START, &be_bytes(&[sector, 0, size]))
            .await?;
        for part in data.chunks(CHUNK) {
            let mut chunk = [0xff; CHUNK];
            chunk[..part.len()].copy_from_slice(part);
            self.call(MEMORY_WRITE, &chunk).await?;
        }
        self.get(MEMORY_WRITE_END).await.map(|_| ())
    }

    /// La luz de fábrica, si es la ola de colores.
    async fn factory_wave(&self) -> Option<[u8; LED_SIZE]> {
        let chunk = self.read_chunk(ROM_PROFILE, LEDS as u16).await?;
        chunk[..LED_SIZE]
            .try_into()
            .ok()
            .filter(|led: &[u8; LED_SIZE]| led[0] == LED_WAVE)
    }

    async fn profile_sector(&self) -> Option<u16> {
        let d = self.get(GET_CURRENT_PROFILE).await?;
        Some(u16::from_be_bytes([*d.first()?, *d.get(1)?]))
    }

    async fn wave_active(&self) -> Option<bool> {
        let sector = self.profile_sector().await?;
        Some(self.read_chunk(sector, LEDS as u16).await?[0] == LED_WAVE)
    }

    /// Copia la ola de fábrica al perfil en uso, sin tocar nada más de él.
    async fn write_wave(&self) -> Option<()> {
        let wave = self.factory_wave().await?;
        let sector = self.profile_sector().await?;
        if sector >= FIRST_ROM_SECTOR {
            // Usa un perfil de fábrica, que no se puede escribir.
            return self.wave_active().await?.then_some(());
        }
        let info = self.get(GET_INFO).await?;
        let size = usize::from(u16::from_be_bytes([*info.get(7)?, *info.get(8)?]));
        if !SECTOR_SIZES.contains(&size) {
            return None;
        }
        let current = self.read_sector(sector, size).await?;
        let updated = with_wave(&current, &wave)?;
        if updated == current {
            return Some(());
        }
        let level = self.get(GET_CURRENT_DPI_INDEX).await?.first().copied()?;
        self.write_sector(sector, &updated).await?;
        if self.read_sector(sector, size).await? != updated {
            return None;
        }
        // El ratón aplica el perfil al elegirlo, y entonces vuelve a su DPI inicial.
        self.call(SET_CURRENT_PROFILE, &be_bytes(&[sector])).await?;
        self.call(SET_CURRENT_DPI_INDEX, &[level]).await.map(|_| ())
    }

    /// Perfil y nivel de DPI que el ratón usa ahora.
    async fn current(&self) -> (Option<u16>, Option<u8>) {
        let profile = self.profile_sector().await;
        let dpi = self
            .get(GET_CURRENT_DPI_INDEX)
            .await
            .and_then(|d| d.first().copied());
        (profile, dpi)
    }
}

/// Abre el nodo HID++ del ratón. `None` si no lo tiene.
fn open_node(vendor: u16, product: u16) -> Option<std::io::Result<File>> {
    let path = find_node(vendor, product)?;
    Some(
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_NONBLOCK)
            .open(path),
    )
}

/// Las respuestas del ratón llegan a todos los que lo tienen abierto: de una en una.
static LIGHTING: Mutex<()> = Mutex::const_new(());

/// Si el ratón muestra la ola de colores. `None` si no la trae de fábrica o no hay
/// permiso para preguntárselo.
pub async fn wave_active(vendor: u16, product: u16) -> Option<bool> {
    let _guard = LIGHTING.lock().await;
    let mouse = Mouse::open(open_node(vendor, product)?.ok()?).await?;
    mouse.factory_wave().await?;
    mouse.wave_active().await
}

/// Guarda la ola de colores en el perfil en uso del ratón.
pub async fn set_wave(vendor: u16, product: u16) -> Result<(), String> {
    let _guard = LIGHTING.lock().await;
    let write = async {
        let mouse = Mouse::open(open_node(vendor, product)?.ok()?).await?;
        mouse.write_wave().await
    };
    write
        .await
        .ok_or_else(|| t!("ratbag.wave_failed").into_owned())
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
    let file = match open_node(vendor, product) {
        Some(Ok(file)) => file,
        Some(Err(e)) if e.kind() == ErrorKind::PermissionDenied => return WatchStatus::NoAccess,
        _ => return WatchStatus::Unsupported,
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
    fn writes_only_the_lights_of_a_profile() {
        // Valor de referencia de CRC-CCITT con inicio 0xffff.
        assert_eq!(crc(b"123456789"), 0x29b1);

        let wave = [LED_WAVE, 0, 0, 0, 0, 0, 0, 0x40, 1, 0, 0x1f];
        let mut profile: Vec<u8> = (0..=254).collect();
        assert_eq!(with_wave(&profile, &wave), None, "suma de control mala");

        let sum = crc(&profile[..253]).to_be_bytes();
        profile[253..].copy_from_slice(&sum);
        let out = with_wave(&profile, &wave).unwrap();
        assert_eq!(out[..LEDS], profile[..LEDS]);
        assert_eq!(out[LEDS..252], wave.repeat(4));
        assert_eq!(out[252], profile[252]);
        assert_eq!(crc(&out[..253]).to_be_bytes(), out[253..]);
        // Ya puesta: no hay nada que escribir.
        assert_eq!(with_wave(&out, &wave).unwrap(), out);
        assert_eq!(with_wave(&[1, 2], &wave), None);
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
