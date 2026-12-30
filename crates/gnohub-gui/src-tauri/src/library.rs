//! Definiciones de periféricos que llegan de fuera del paquete:
//!
//! - **De GitHub**: la carpeta `devices/` del repo, sin esperar a una release.
//!   Se guardan en `~/.local/share/gnohub/downloaded-devices/`, que solo toca la app.
//! - **De un archivo**: un JSON (con su imagen, si tiene) que elige la persona. Se
//!   guardan en `~/.config/gnohub/devices/`, con las suyas.
//!
//! Todo se valida antes de escribirlo, y nunca se escribe fuera de esas carpetas.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use base64::Engine;
use rust_i18n::t;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::definitions;
use crate::updates::{REPO, http};

const MAX_BYTES: usize = 2 * 1024 * 1024;
/// Versión de la app que hizo la última descarga (ver `definitions::search_dirs`).
const VERSION_FILE: &str = ".app-version";

pub fn downloaded_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|b| b.data_local_dir().join("gnohub/downloaded-devices"))
}

/// Si la descarga la hizo esta versión de la app; si no, lo del paquete es más nuevo.
pub fn downloaded_by_this_version(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join(VERSION_FILE))
        .is_ok_and(|v| v.trim() == env!("CARGO_PKG_VERSION"))
}

fn extension(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Nombre de archivo sin carpetas ni archivos ocultos.
fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

fn is_definition(name: &str) -> bool {
    plain_name(name) && extension(name) == "json" && name != "schema.json"
}

fn is_image(name: &str) -> bool {
    plain_name(name)
        && matches!(
            extension(name).as_str(),
            "svg" | "png" | "jpg" | "jpeg" | "webp"
        )
}

/// Valida un JSON de fuera y devuelve su definición, con la imagen sin cargar.
fn validate(bytes: &[u8]) -> Result<definitions::Definition, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    let def = definitions::parse(text)?;
    definitions::check(&def)?;
    if let Some(image) = def.image.as_deref().filter(|i| !is_image(i)) {
        return Err(t!("definitions.image_name", image = image).into_owned());
    }
    Ok(def)
}

/// Un SVG se lee como texto; si no lo es, la definición no cargaría.
fn check_image(name: &str, bytes: &[u8]) -> Result<(), String> {
    if extension(name) == "svg" && std::str::from_utf8(bytes).is_err() {
        return Err(t!("definitions.bad_image", image = name).into_owned());
    }
    Ok(())
}

/// Escribe el archivo entero o nada.
fn write(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    let tmp = dir.join(format!(".{name}.tmp"));
    std::fs::write(&tmp, bytes)
        .and_then(|()| std::fs::rename(&tmp, dir.join(name)))
        .map_err(|e| t!("definitions.save_failed", name = name, error = e).into_owned())
}

fn create_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| t!("definitions.save_failed", name = dir.display(), error = e).into_owned())
}

// ---------------------------------------------------------------- GitHub

/// Elemento de la API de contenidos de GitHub.
#[derive(Debug, Clone, Deserialize)]
struct RemoteFile {
    name: String,
    /// Hash del blob de git: permite saber si cambió sin descargarlo.
    sha: String,
    size: usize,
    #[serde(rename = "type")]
    kind: String,
    download_url: Option<String>,
}

/// Hash con el que git (y la API de GitHub) identifica el contenido de un archivo.
fn blob_sha(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", bytes.len()));
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// La primera copia local con exactamente ese contenido.
fn local_copy(dirs: &[PathBuf], file: &RemoteFile) -> Option<Vec<u8>> {
    dirs.iter()
        .filter_map(|d| std::fs::read(d.join(&file.name)).ok())
        .find(|bytes| blob_sha(bytes) == file.sha)
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct DownloadResult {
    /// Nombres de los modelos nuevos o con cambios.
    pub updated: Vec<String>,
    /// Definiciones que no se pudieron usar, con el motivo.
    pub skipped: Vec<String>,
}

async fn fetch(client: &reqwest::Client, file: &RemoteFile) -> Result<Vec<u8>, String> {
    let too_big = || t!("definitions.too_big", name = file.name).into_owned();
    if file.size > MAX_BYTES {
        return Err(too_big());
    }
    let url = file
        .download_url
        .as_deref()
        .filter(|u| u.starts_with(&format!("https://raw.githubusercontent.com/{REPO}/")))
        .ok_or_else(|| t!("definitions.bad_download", name = file.name).into_owned())?;
    let bytes = client
        .get(url)
        .send()
        .await
        .map_err(|e| t!("updates.github_unreachable", error = e).into_owned())?
        .error_for_status()
        .map_err(|e| t!("updates.github_error", error = e).into_owned())?
        .bytes()
        .await
        .map_err(|e| t!("updates.github_unreachable", error = e).into_owned())?;
    if blob_sha(&bytes) != file.sha {
        return Err(t!("definitions.bad_download", name = file.name).into_owned());
    }
    Ok(bytes.to_vec())
}

/// Deja en `target` lo que hay en el repo y no viene ya con la app. `contents` tiene
/// los archivos remotos ya obtenidos, por nombre. No se borra nada hasta haber
/// escrito lo nuevo.
fn install_downloaded(
    target: &Path,
    bundled: &[PathBuf],
    remote: &[RemoteFile],
    contents: &BTreeMap<String, Vec<u8>>,
    mut skipped: Vec<String>,
) -> Result<DownloadResult, String> {
    create_dir(target)?;
    let same = |dirs: &[PathBuf], name: &str| {
        // Solo cuenta la primera copia: es la que cargaría la app.
        dirs.iter()
            .find_map(|d| std::fs::read(d.join(name)).ok())
            .is_some_and(|local| contents.get(name) == Some(&local))
    };
    // La copia que ya había de un modelo, con su imagen.
    let keep_previous = |keep: &mut BTreeSet<String>, name: &str| {
        keep.insert(name.to_owned());
        let old = std::fs::read(target.join(name)).ok();
        keep.extend(old.and_then(|b| validate(&b).ok()?.image));
    };
    let mut keep = BTreeSet::new();
    let mut updated = Vec::new();
    for file in remote.iter().filter(|f| is_definition(&f.name)) {
        let Some(json) = contents.get(&file.name) else {
            // No se pudo descargar: se conserva la copia anterior.
            keep_previous(&mut keep, &file.name);
            continue;
        };
        let checked = validate(json).and_then(|def| {
            if let Some(image) = &def.image {
                let bytes = contents
                    .get(image)
                    .ok_or_else(|| t!("definitions.bad_image", image = image).into_owned())?;
                check_image(image, bytes)?;
            }
            Ok(def)
        });
        let def = match checked {
            Ok(def) => def,
            Err(e) => {
                skipped.push(format!("{}: {e}", file.name));
                keep_previous(&mut keep, &file.name);
                continue;
            }
        };
        let names: Vec<&str> = std::iter::once(file.name.as_str())
            .chain(def.image.as_deref())
            .collect();
        if names.iter().all(|n| same(bundled, n)) {
            continue; // Ya viene con la app.
        }
        let own = [target.to_path_buf()];
        if !names.iter().all(|n| same(&own, n)) {
            // La imagen primero: el JSON nunca apunta a una que falte.
            for name in names.iter().rev() {
                write(target, name, &contents[*name])?;
            }
            updated.push(def.name.clone());
        }
        keep.extend(names.into_iter().map(String::from));
    }
    // Lo que ya no está en el repo, o ya trae el paquete. Primero los JSON.
    let mut stale: Vec<String> = std::fs::read_dir(target)
        .map_err(|e| e.to_string())?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| (is_definition(n) || is_image(n)) && !keep.contains(n))
        .collect();
    stale.sort_by_key(|n| !is_definition(n));
    for name in stale {
        let _ = std::fs::remove_file(target.join(name));
    }
    write(target, VERSION_FILE, env!("CARGO_PKG_VERSION").as_bytes())?;
    Ok(DownloadResult { updated, skipped })
}

/// Descarga del repo las definiciones nuevas o cambiadas.
#[tauri::command]
pub async fn definitions_download() -> Result<DownloadResult, String> {
    let target = downloaded_dir().ok_or_else(|| t!("common.no_home").into_owned())?;
    download_into(&target, &definitions::bundled_dirs()).await
}

async fn download_into(target: &Path, bundled: &[PathBuf]) -> Result<DownloadResult, String> {
    let client = http()?;
    let remote: Vec<RemoteFile> = client
        .get(format!(
            "https://api.github.com/repos/{REPO}/contents/devices"
        ))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| t!("updates.github_unreachable", error = e).into_owned())?
        .error_for_status()
        .map_err(|e| t!("updates.github_error", error = e).into_owned())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    let mut local = vec![target.to_path_buf()];
    local.extend_from_slice(bundled);

    let mut contents = BTreeMap::new();
    let mut skipped = Vec::new();
    for file in remote
        .iter()
        .filter(|f| f.kind == "file" && (is_definition(&f.name) || is_image(&f.name)))
    {
        let bytes = match local_copy(&local, file) {
            Some(bytes) => Ok(bytes),
            None => fetch(&client, file).await,
        };
        match bytes {
            Ok(bytes) => drop(contents.insert(file.name.clone(), bytes)),
            Err(e) => skipped.push(format!("{}: {e}", file.name)),
        }
    }
    install_downloaded(target, bundled, &remote, &contents, skipped)
}

// ---------------------------------------------------------------- Archivo

/// Archivo elegido en la interfaz.
#[derive(Debug, Deserialize)]
pub struct ImportedFile {
    name: String,
    /// Contenido en base64.
    data: String,
}

/// Importa definiciones elegidas por la persona. O se importan todas o ninguna.
/// Si ya había un archivo con ese nombre, el anterior queda como `.bak`.
/// Devuelve los nombres de los modelos.
#[tauri::command]
pub fn definitions_import(files: Vec<ImportedFile>) -> Result<Vec<String>, String> {
    let dir = definitions::user_dir().ok_or_else(|| t!("common.no_home").into_owned())?;
    let mut contents = BTreeMap::new();
    for file in files {
        if !is_definition(&file.name) && !is_image(&file.name) {
            return Err(t!("definitions.bad_name", name = file.name).into_owned());
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&file.data)
            .map_err(|e| e.to_string())?;
        if bytes.len() > MAX_BYTES {
            return Err(t!("definitions.too_big", name = file.name).into_owned());
        }
        contents.insert(file.name, bytes);
    }
    import_into(&dir, &contents)
}

fn import_into(dir: &Path, contents: &BTreeMap<String, Vec<u8>>) -> Result<Vec<String>, String> {
    // Modelos que ya define otro archivo del usuario: solo se cargaría uno de los dos.
    let mut taken: BTreeMap<String, String> = BTreeMap::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !is_definition(&name) || contents.contains_key(&name) {
            continue;
        }
        if let Ok(def) = definitions::load(&entry.path()) {
            taken.extend(def.matches.into_iter().map(|m| (m, name.clone())));
        }
    }

    let mut models = Vec::new();
    let mut write_list: Vec<&str> = Vec::new();
    for (name, json) in contents.iter().filter(|(n, _)| is_definition(n)) {
        let fail = |e: String| format!("{name}: {e}");
        let def = validate(json).map_err(fail)?;
        for id in &def.matches {
            if let Some(file) = taken.insert(id.clone(), name.clone())
                && file != *name
            {
                return Err(fail(
                    t!("definitions.already_defined", id = id, file = file).into_owned(),
                ));
            }
        }
        if let Some(image) = &def.image {
            if let Some((key, bytes)) = contents.get_key_value(image) {
                check_image(image, bytes).map_err(fail)?;
                write_list.push(key);
            } else if !dir.join(image).is_file() {
                return Err(fail(
                    t!("definitions.image_missing", image = image).into_owned(),
                ));
            }
        }
        write_list.push(name);
        models.push(def.name);
    }
    if models.is_empty() {
        return Err(t!("definitions.no_json").into_owned());
    }

    create_dir(dir)?;
    for name in write_list {
        let path = dir.join(name);
        if std::fs::read(&path).is_ok_and(|old| old != contents[name]) {
            std::fs::copy(&path, dir.join(format!("{name}.bak")))
                .map_err(|e| t!("definitions.save_failed", name = name, error = e).into_owned())?;
        }
        write(dir, name, &contents[name])?;
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Carpeta temporal propia de cada test, que se borra al terminar.
    struct Temp(PathBuf);
    impl Temp {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("gnohub-test-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn json(name: &str, id: &str, image: Option<&str>) -> Vec<u8> {
        let mut v = serde_json::json!({ "name": name, "match": [id] });
        if let Some(i) = image {
            v["image"] = i.into();
        }
        v.to_string().into_bytes()
    }

    fn files(list: &[(&str, Vec<u8>)]) -> BTreeMap<String, Vec<u8>> {
        list.iter()
            .map(|(n, b)| (n.to_string(), b.clone()))
            .collect()
    }

    fn remote(names: &[&str]) -> Vec<RemoteFile> {
        names
            .iter()
            .map(|n| RemoteFile {
                name: n.to_string(),
                sha: String::new(),
                size: 0,
                kind: "file".into(),
                download_url: None,
            })
            .collect()
    }

    #[test]
    fn hashes_like_git() {
        // `echo hello | git hash-object --stdin`
        assert_eq!(
            blob_sha(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }

    #[test]
    fn only_plain_names() {
        assert!(is_definition("a.json") && is_image("a.svg"));
        for bad in ["../a.json", "x/a.json", ".a.json", "schema.json", "a.sh"] {
            assert!(!is_definition(bad), "{bad}");
        }
        assert!(!is_image("../a.svg"));
    }

    #[test]
    fn download_keeps_only_what_the_app_lacks() {
        let (target, bundled) = (Temp::new("dl-target"), Temp::new("dl-bundled"));
        let old = json("Viejo", "1:1", None);
        std::fs::write(bundled.0.join("old.json"), &old).unwrap();
        std::fs::write(target.0.join("gone.json"), json("Quitado", "1:9", None)).unwrap();
        let got = files(&[
            ("old.json", old),
            ("new.json", json("Nuevo", "1:2", Some("new.svg"))),
            ("new.svg", b"<svg/>".to_vec()),
            ("bad.json", b"{\"campo\":1}".to_vec()),
        ]);
        let list = remote(&["old.json", "new.json", "new.svg", "bad.json"]);
        let dirs = [bundled.0.clone()];
        let run = || install_downloaded(&target.0, &dirs, &list, &got, vec![]).unwrap();

        let first = run();
        assert_eq!(first.updated, ["Nuevo"]);
        assert_eq!(first.skipped.len(), 1);
        assert!(definitions::load(&target.0.join("new.json")).is_ok());
        assert!(!target.0.join("old.json").exists());
        assert!(!target.0.join("gone.json").exists());
        assert!(downloaded_by_this_version(&target.0));
        // La segunda vez no hay nada nuevo.
        assert!(run().updated.is_empty());
    }

    #[test]
    fn failed_download_keeps_the_previous_copy() {
        let target = Temp::new("dl-failed");
        std::fs::write(target.0.join("a.json"), json("A", "1:1", Some("a.svg"))).unwrap();
        std::fs::write(target.0.join("a.svg"), "<svg/>").unwrap();
        let list = remote(&["a.json", "a.svg"]);
        install_downloaded(&target.0, &[], &list, &BTreeMap::new(), vec![]).unwrap();
        assert!(target.0.join("a.json").exists() && target.0.join("a.svg").exists());
        // Igual si llega el JSON pero falla su imagen.
        let half = files(&[("a.json", json("A2", "1:1", Some("a.svg")))]);
        let result = install_downloaded(&target.0, &[], &list, &half, vec![]).unwrap();
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(
            definitions::load(&target.0.join("a.json")).unwrap().name,
            "A"
        );
    }

    #[test]
    fn imports_json_with_its_image() {
        let dir = Temp::new("import");
        let missing = files(&[("a.json", json("A", "1:1", Some("a.svg")))]);
        assert!(import_into(&dir.0, &missing).is_err());
        let ok = files(&[
            ("a.json", json("A", "1:1", Some("a.svg"))),
            ("a.svg", b"<svg/>".to_vec()),
        ]);
        assert_eq!(import_into(&dir.0, &ok).unwrap(), ["A"]);
        assert!(definitions::load(&dir.0.join("a.json")).is_ok());

        // Reemplazar conserva el anterior; otro archivo para el mismo modelo se rechaza.
        let newer = files(&[("a.json", json("A2", "1:1", None))]);
        import_into(&dir.0, &newer).unwrap();
        assert!(dir.0.join("a.json.bak").exists());
        let clash = files(&[("b.json", json("B", "0001:0001", None))]);
        assert!(import_into(&dir.0, &clash).is_err());
        assert!(!dir.0.join("b.json").exists());
    }

    #[test]
    fn import_rejects_images_outside_the_folder() {
        let dir = Temp::new("import-path");
        let bad = files(&[("a.json", json("A", "1:1", Some("../../secret.svg")))]);
        assert!(import_into(&dir.0, &bad).is_err());
        assert!(import_into(&dir.0, &files(&[("a.svg", b"<svg/>".to_vec())])).is_err());
    }

    /// Contra el repo real: `cargo test -p gnohub-gui -- --ignored downloads_from_github`.
    #[tokio::test]
    #[ignore]
    async fn downloads_from_github() {
        let target = Temp::new("github");
        let result = download_into(&target.0, &[]).await.unwrap();
        println!("{result:?}");
        assert!(result.skipped.is_empty());
        assert!(!result.updated.is_empty());
        let again = download_into(&target.0, &[]).await.unwrap();
        assert!(again.updated.is_empty());
    }
}
