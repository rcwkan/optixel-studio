//! Remote photo sources: a local Immich server and Google Photos.
//!
//! Originals are downloaded to `<data dir>/remote/<source>/<album>/` and imported like any
//! folder, so develop, sidecars and export work unchanged; exports can be uploaded back.
//! Immich authenticates with an API key. Google Photos goes through the Picker API (the
//! Library API no longer lists a user's photos, but still accepts uploads) with the user's
//! own OAuth "Desktop app" client. Secrets live in the OS keychain.

use crate::{
    Core, Settings, ai, catalog,
    develop::{self, es},
};
use base64::Engine;
use rayon::prelude::*;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tauri::{
    AppHandle, LogicalPosition, LogicalSize, Manager, PhysicalPosition, PhysicalSize, Rect,
    Webview, WebviewBuilder, WebviewUrl, WebviewWindowBuilder,
    webview::{DownloadEvent, NewWindowResponse},
};

const IMMICH_KEY: &str = "remote:immich";
/// Keychain entry holding `{client_secret, refresh_token}`.
const GOOGLE_KEY: &str = "remote:google-photos";
const GOOGLE_TOKEN: &str = "https://oauth2.googleapis.com/token";
const PICKER: &str = "https://photospicker.googleapis.com/v1";
pub const GOOGLE_WEBVIEW_LABEL: &str = "google-photos-webview";
pub const GOOGLE_WEBVIEW_CHILD_LABEL: &str = "google-photos-child";
const GOOGLE_PHOTOS_WEB_URL: &str = "https://photos.google.com/";
const GOOGLE_WEBVIEW_DATA_STORE_ID: [u8; 16] = *b"optixel-gphoto01";
const MAX_ZIP_ENTRY_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 5_000;
const MAX_ZIP_TOTAL_BYTES: u64 = 10 * 1024 * 1024 * 1024;

#[cfg(target_os = "macos")]
const GOOGLE_WEBVIEW_USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15";
#[cfg(target_os = "windows")]
const GOOGLE_WEBVIEW_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36 Edg/133.0.0.0";
#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
const GOOGLE_WEBVIEW_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15";

const APPLE_KEY: &str = "remote:apple-photos";
const AMAZON_KEY: &str = "remote:amazon-photos";
const ADOBE_KEY: &str = "remote:adobe-photos";

type Reply = Result<ureq::http::Response<ureq::Body>, ureq::Error>;

/// No overall deadline (originals can be large); a stalled read gives up after a minute.
pub(crate) fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .build()
        .into()
}

fn format_http_error(what: &str, status: u16, body: &str) -> String {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| match v.get("message") {
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Some(Value::Array(arr)) => {
                let parts: Vec<&str> = arr.iter().filter_map(|x| x.as_str()).filter(|s| !s.trim().is_empty()).collect();
                if parts.is_empty() { None } else { Some(parts.join("; ")) }
            }
            _ => None,
        })
        .unwrap_or_else(|| body.trim().chars().take(300).collect::<String>());
    format!("{what} returned HTTP {status}: {detail}")
}

pub(crate) fn json_of(what: &str, reply: Reply) -> Result<Value, String> {
    let mut r = reply.map_err(|e| format!("{what}: {e}"))?;
    let status = r.status().as_u16();
    let body = r.body_mut().read_to_string().map_err(es)?;
    if status >= 400 {
        return Err(format_http_error(what, status, &body));
    }
    if body.trim().is_empty() {
        return Ok(Value::Null); // 204 No Content
    }
    serde_json::from_str(&body).map_err(|_| format!("{what} did not reply with JSON; check the address"))
}

pub(crate) fn update_settings(core: &Core, f: impl FnOnce(&mut Settings)) -> Result<Settings, String> {
    let s = {
        let mut s = core.settings.lock().unwrap();
        f(&mut s);
        s.clone()
    };
    core.save_settings()?;
    Ok(s)
}

pub fn disconnect(core: &Core, source: &str) -> Result<Settings, String> {
    match source {
        "immich" => {
            ai::set_key(IMMICH_KEY, "")?;
            update_settings(core, |s| {
                s.immich_url.clear();
                s.immich_show_all = true;
                s.immich_albums = None;
            })
        }
        "google" => {
            ai::set_key(GOOGLE_KEY, "")?;
            update_settings(core, |s| {
                s.google_client_id.clear();
                s.google_webview_enabled = false;
            })
        }
        "apple" => {
            ai::set_key(APPLE_KEY, "")?;
            update_settings(core, |s| s.apple_photos_path.clear())
        }
        "amazon" => {
            ai::set_key(AMAZON_KEY, "")?;
            update_settings(core, |s| s.amazon_photos_path.clear())
        }
        "adobe" => {
            ai::set_key(ADOBE_KEY, "")?;
            update_settings(core, |s| s.adobe_cloud_path.clear())
        }
        _ => Err(format!("unknown source '{source}'")),
    }
}

// ---------------------------------------------------------------------------
// Immich
// ---------------------------------------------------------------------------

/// `host:2283`, `http://host:2283/`, `…/api` → `http://host:2283`.
fn immich_base(url: &str) -> String {
    let u = url.trim().trim_end_matches('/');
    let u = u.strip_suffix("/api").unwrap_or(u);
    if u.contains("://") { u.into() } else { format!("http://{u}") }
}

fn immich_albums_at(url: &str, key: &str) -> Result<Vec<Value>, String> {
    let v = json_of("Immich", agent().get(&format!("{url}/api/albums")).header("x-api-key", key).call())?;
    let albums = v.as_array().ok_or("Immich did not return an album list")?;
    Ok(albums.iter().map(|a| json!({"id": a["id"], "name": a["albumName"], "count": a["assetCount"]})).collect())
}

fn validate_immich_url(url: &str) -> Result<(), String> {
    let parsed = tauri::Url::parse(url).map_err(|e| format!("invalid Immich address: {e}"))?;
    if (parsed.scheme() != "http" && parsed.scheme() != "https") || parsed.host_str().is_none() {
        return Err("Immich address must use http or https".into());
    }
    Ok(())
}

pub(crate) fn immich(core: &Core) -> Result<(String, String), String> {
    let url = core.settings.lock().unwrap().immich_url.clone();
    if url.is_empty() {
        return Err("Immich is not connected".into());
    }
    validate_immich_url(&url)?;
    let key = ai::key(IMMICH_KEY).ok_or("Immich is not connected")?;
    Ok((url, key))
}

/// Checks the address and key (listing albums needs `album.read`), then stores both.
pub fn immich_connect(core: &Core, url: &str, key: &str) -> Result<Settings, String> {
    let url = immich_base(url);
    validate_immich_url(&url)?;
    let key = key.trim();
    immich_albums_at(&url, key)?;
    ai::set_key(IMMICH_KEY, key)?;
    update_settings(core, |s| s.immich_url = url)
}

pub fn immich_albums(core: &Core) -> Result<Vec<Value>, String> {
    let (url, key) = immich(core)?;
    immich_albums_at(&url, &key)
}

/// Catalog path of an Immich photo: `immich://<asset id>`.
pub fn immich_id(path: &str) -> Option<&str> {
    path.strip_prefix("immich://")
}

/// Validates that a remote asset identifier is a single safe URL path segment.
fn is_safe_asset_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && !id.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | '%'))
}

fn is_https_url(url: &str) -> bool {
    tauri::Url::parse(url).is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some())
}

/// Photos per page when browsing an album; the grid asks for the next page as you scroll.
const PAGE: u32 = 250;

/// Every image of an album (`Some("all")` for all images, `None` for favorites, `Some(id)` for a specific album), page by page.
pub fn immich_assets(core: &Core, album: Option<&str>) -> Result<Vec<Value>, String> {
    let (url, key) = immich(core)?;
    let (mut out, mut page) = (vec![], Some(1));
    while let Some(p) = page {
        let (assets, next) = immich_page(&url, &key, album, p, "asc")?;
        out.extend(assets);
        page = next;
    }
    Ok(out)
}

/// One page of an album's images (`Some("all")` for all images, `None` for favorites, `Some(id)`
/// for a specific album), ordered `asc` or `desc` by capture date, plus the next page number if there is one.
fn immich_page(url: &str, key: &str, album: Option<&str>, page: u32, order: &str) -> Result<(Vec<Value>, Option<u32>), String> {
    // ponytail: pre-3.2 search fields (deprecated, still served by Immich 3.x) keep older servers working; move to `filter` + `cursor` once those are rare
    let order = if order == "desc" { "desc" } else { "asc" };
    let mut q = json!({"type": "IMAGE", "size": PAGE, "page": page, "order": order, "withExif": true});
    match album {
        Some("all") => {}
        Some(id) => q["albumIds"] = json!([id]),
        None => q["isFavorite"] = json!(true),
    }
    let r = json_of("Immich", agent().post(&format!("{url}/api/search/metadata")).header("x-api-key", key).send_json(&q))?;
    let mut assets = r["assets"]["items"].as_array().cloned().unwrap_or_default();
    if album.is_none() {
        assets.retain(|a| a["isFavorite"] == true); // a server that ignored the filter would list everything
    }
    let next = r["assets"]["nextPage"].as_str().and_then(|p| p.parse().ok()).filter(|n| *n > page);
    Ok((assets, next))
}

/// Browse an album (`Some("all")` for all images, `None` for favorites, `Some(id)` for a specific
/// album) in place, a page at a time. Each asset becomes an `immich://<id>` catalog row with the
/// server's thumbnail; nothing else downloads until a photo is opened or exported. Page 1 starts
/// the view over, so photos removed in Immich drop out. Returns the next page number, or null at
/// the end. Photos new to the catalog can be culled automatically (Settings › Storage).
pub fn immich_open(core: &Arc<Core>, album: Option<&str>, page: u32, order: Option<&str>) -> Result<Value, String> {
    let (url, key) = immich(core)?;
    let mut r = open_from_immich(core, &url, &key, album, page, order.unwrap_or("asc"))?;
    let added: Vec<i64> = serde_json::from_value(r["added"].take()).unwrap_or_default();
    crate::auto::after_import(core, added, "immich");
    Ok(r)
}

fn open_from_immich(core: &Core, url: &str, key: &str, album: Option<&str>, page: u32, order: &str) -> Result<Value, String> {
    let (assets, next) = immich_page(url, key, album, page.max(1), order)?;
    let member = album.unwrap_or("favorites");
    let (mut need_thumb, mut added) = (vec![], vec![]);
    {
        let mut c = core.db();
        let tx = c.transaction().map_err(es)?;
        if page <= 1 {
            tx.execute("DELETE FROM immich_albums WHERE album = ?", [member]).map_err(es)?;
        }
        for a in &assets {
            let (Some(asset), Some(name)) = (a["id"].as_str(), a["originalFileName"].as_str()) else { continue };
            if !is_safe_asset_id(asset) {
                continue;
            }
            let (path, x) = (format!("immich://{asset}"), &a["exifInfo"]);
            let m = catalog::Meta {
                // localDateTime is the wall-clock capture time, as the catalog stores it
                captured_at: a["localDateTime"].as_str().and_then(|t| t.get(..19)).map(|t| t.replace('T', " ")),
                camera: catalog::camera_name(x["make"].as_str().map(String::from), x["model"].as_str().map(String::from)),
                lens: x["lensModel"].as_str().map(String::from),
                iso: x["iso"].as_i64(),
                aperture: x["fNumber"].as_f64(),
                shutter: x["exposureTime"].as_str().map(String::from),
                focal_length: x["focalLength"].as_f64(),
                orientation: 1,
                latitude: x["latitude"].as_f64().filter(|v| v.is_finite() && (-90.0..=90.0).contains(v)),
                longitude: x["longitude"].as_f64().filter(|v| v.is_finite() && (-180.0..=180.0).contains(v)),
            };
            if let Some(id) = catalog::add_photo(&tx, &path, "Immich", name, &m, &develop::Develop::default())? {
                let (w, h) = (a["width"].as_i64().or(x["exifImageWidth"].as_i64()), a["height"].as_i64().or(x["exifImageHeight"].as_i64()));
                tx.execute("UPDATE photos SET width = ?, height = ? WHERE id = ?", (w.unwrap_or(0), h.unwrap_or(0), id)).map_err(es)?;
                added.push(id);
            }
            // A master's stars and pick/reject follow Immich (changes made here are pushed as they
            // happen): rating 1-5 = stars, -1 = rejected (stars kept), favorite = pick.
            let rating = x["rating"].as_i64();
            tx.execute(
                "UPDATE photos SET rating = CASE WHEN ?1 = -1 THEN rating ELSE ?2 END,
                   flag = CASE WHEN ?1 = -1 THEN -1 WHEN ?3 THEN 1 ELSE 0 END
                 WHERE path = ?4 AND master_id IS NULL",
                (rating, rating.unwrap_or(0).clamp(0, 5), a["isFavorite"] == true, &path),
            )
            .map_err(es)?;
            tx.execute("INSERT OR IGNORE INTO immich_albums (album, path) VALUES (?, ?)", (member, &path)).map_err(es)?;
            let mut st = tx.prepare_cached("SELECT id FROM photos WHERE path = ? AND master_id IS NULL").map_err(es)?;
            for id in st.query_map([&path], |r| r.get::<_, i64>(0)).map_err(es)?.flatten() {
                let tp = core.thumb_path(id);
                if fs::metadata(&tp).map_or(true, |m| m.len() == 0) {
                    need_thumb.push((id, asset));
                }
            }
        }
        tx.commit().map_err(es)?;
    }
    let (agent, done) = (agent(), AtomicUsize::new(0));
    let written: Vec<i64> = need_thumb
        .par_iter()
        .filter_map(|(id, asset)| {
            let res = fetch_immich_thumb(&agent, url, key, asset).and_then(|img| catalog::write_jpeg(&core.thumb_path(*id), &img));
            if let Err(e) = &res {
                eprintln!("immich thumbnail {asset}: {e}");
            }
            let n = done.fetch_add(1, Ordering::Relaxed) + 1;
            core.emit("import-progress", json!({"label": "Loading thumbnails", "done": n, "total": need_thumb.len()}));
            res.ok().map(|()| *id)
        })
        .collect();
    if !written.is_empty() {
        let mut c = core.db();
        let tx = c.transaction().map_err(es)?;
        {
            let mut st = tx.prepare_cached("UPDATE photos SET thumb_v = thumb_v + 1 WHERE id = ?").map_err(es)?;
            for id in &written {
                st.execute([id]).map_err(es)?;
            }
        }
        tx.commit().map_err(es)?;
    }
    core.emit("catalog-changed", json!({}));
    Ok(json!({"next": next, "added": added}))
}

fn fetch_immich_thumb(agent: &ureq::Agent, url: &str, key: &str, asset: &str) -> Result<image::DynamicImage, String> {
    let get_bytes = |endpoint: &str| -> Result<Vec<u8>, String> {
        let mut last_err = String::new();
        for attempt in 0..2 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(150));
            }
            match agent.get(endpoint).header("x-api-key", key).call() {
                Ok(mut r) if r.status().as_u16() < 400 => match r.body_mut().with_config().limit(25 * 1024 * 1024).read_to_vec() {
                    Ok(bytes) => return Ok(bytes),
                    Err(e) => last_err = es(e),
                },
                Ok(r) => last_err = format!("HTTP {}", r.status().as_u16()),
                Err(e) => last_err = es(e),
            }
        }
        Err(last_err)
    };
    let thumb_url = format!("{url}/api/assets/{asset}/thumbnail");
    let preview_url = format!("{url}/api/assets/{asset}/thumbnail?size=preview");
    let mut img = match get_bytes(&thumb_url).and_then(|b| image::load_from_memory(&b).map_err(es)) {
        Ok(img) => img,
        Err(_) => {
            let bytes = get_bytes(&preview_url)?;
            image::load_from_memory(&bytes).map_err(es)?
        }
    };
    if img.width() > 600 || img.height() > 600 {
        img = img.thumbnail(600, 600);
    }
    Ok(img)
}

/// Mirror these photos' stars and pick/reject to Immich: stars → rating 1-5 (none → unrated),
/// reject → rating -1, pick → favorite. Masters only; virtual copies stay local.
pub fn immich_push(core: &Core, ids: &[i64]) -> Result<(), String> {
    push_to_immich(core, ids, || immich(core))
}

fn push_to_immich(core: &Core, ids: &[i64], creds: impl FnOnce() -> Result<(String, String), String>) -> Result<(), String> {
    // One push at a time, each reading the catalog as it runs, so the last one sends the latest state.
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let photos = catalog::query(&core.db(), &catalog::Filter { ids: Some(ids.to_vec()), ..Default::default() })?;
    let mut groups: HashMap<(Option<i64>, bool), Vec<&str>> = HashMap::new();
    for p in photos.iter().filter(|p| p.master_id.is_none()) {
        let Some(asset) = immich_id(&p.path) else { continue };
        let rating = if p.flag == -1 { Some(-1) } else { Some(p.rating).filter(|r| *r > 0) };
        groups.entry((rating, p.flag == 1)).or_default().push(asset);
    }
    if groups.is_empty() {
        return Ok(());
    }
    let (url, key) = creds()?;
    let agent = agent();
    for ((rating, favorite), assets) in groups {
        let body = json!({"ids": assets, "rating": rating, "isFavorite": favorite});
        json_of("Immich", agent.put(&format!("{url}/api/assets")).header("x-api-key", &key).send_json(&body))?;
    }
    Ok(())
}

/// The file an `immich://<id>` photo edits from, downloaded once: the original, or for
/// formats Optixel can't decode (HEIC…) Immich's full-size JPEG/WebP rendition.
pub fn immich_original(core: &Core, id: &str) -> Result<PathBuf, String> {
    original_from_immich(core, id, || immich(core))
}

/// Cache of opened Immich photos; clearing it only means downloading them again.
pub fn originals_dir(core: &Core) -> PathBuf {
    core.dir().join("remote").join("Immich").join("originals")
}

/// The downloaded file of an Immich photo, if it was opened before (`Item` names it).
fn cached_original(core: &Core, id: &str) -> Result<(Item, Option<PathBuf>), String> {
    let name: String = core
        .db()
        .query_row("SELECT filename FROM photos WHERE path = ? LIMIT 1", [format!("immich://{id}")], |r| r.get(0))
        .map_err(es)?;
    let it = Item { id: id.into(), name, url: String::new() };
    let stem = local_stem(&it);
    let found = fs::read_dir(originals_dir(core))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .find(|p| develop::is_supported(p) && p.file_stem().is_some_and(|s| s == stem.as_str()));
    Ok((it, found))
}

/// An Immich photo's original if it is downloaded already; never downloads.
pub fn immich_cached(core: &Core, id: &str) -> Option<PathBuf> {
    cached_original(core, id).ok()?.1
}

/// An Immich photo's preview (about 1440 px) straight from the server: enough to analyse it without
/// downloading the original.
pub fn immich_preview(core: &Core, id: &str) -> Result<image::DynamicImage, String> {
    if !is_safe_asset_id(id) {
        return Err("invalid Immich asset id".into());
    }
    let (url, key) = immich(core)?;
    let mut r = agent().get(&format!("{url}/api/assets/{id}/thumbnail?size=preview")).header("x-api-key", &key).call().map_err(es)?;
    if r.status().as_u16() >= 400 {
        return Err(format!("Immich preview: HTTP {}", r.status().as_u16()));
    }
    let bytes = r.body_mut().with_config().limit(25 * 1024 * 1024).read_to_vec().map_err(es)?;
    image::load_from_memory(&bytes).map_err(es)
}

fn immich_asset_lock(id: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, v| v.strong_count() > 0);
    if let Some(existing) = guard.get(id).and_then(|w| w.upgrade()) {
        return existing;
    }
    let lock = Arc::new(Mutex::new(()));
    guard.insert(id.to_string(), Arc::downgrade(&lock));
    lock
}

/// `creds` is only asked for on a cache miss, so downloaded photos open offline.
fn original_from_immich(core: &Core, id: &str, creds: impl FnOnce() -> Result<(String, String), String>) -> Result<PathBuf, String> {
    if !is_safe_asset_id(id) {
        return Err("invalid Immich asset id".into());
    }
    let _lock = immich_asset_lock(id);
    let _guard = _lock.lock().unwrap_or_else(|e| e.into_inner());
    let (mut it, cached) = cached_original(core, id)?;
    if let Some(p) = cached {
        return Ok(p);
    }
    let (dir, stem) = (originals_dir(core), local_stem(&it));
    fs::create_dir_all(&dir).map_err(es)?;
    let (url, key) = creds()?;
    let what = if save_ext(&it.name, "").is_some() { "original" } else { "thumbnail?size=fullsize" };
    it.url = format!("{url}/api/assets/{id}/{what}");
    download(&agent(), &it, ("x-api-key", &key), &dir, &stem)?.ok_or_else(|| format!("{}: Immich sent a format Optixel can't open", it.name))
}

// ---------------------------------------------------------------------------
// Google Photos
// ---------------------------------------------------------------------------

pub(crate) fn open_browser(url: &str) -> Result<(), String> {
    let parsed = tauri::Url::parse(url).map_err(|e| format!("invalid URL ({e}): {url}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(format!("refusing to open non-http/https URL: {url}"));
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace() || "\"'<>^`$|".contains(c)) {
        return Err("invalid characters in browser URL".into());
    }
    let (prog, args): (&str, &[&str]) = if cfg!(target_os = "macos") {
        ("open", &["--"])
    } else if cfg!(windows) {
        ("rundll32", &["url.dll,FileProtocolHandler"])
    } else {
        ("xdg-open", &["--"])
    };
    let mut child =
        Command::new(prog).args(args).arg(url).spawn().map_err(|e| format!("could not open a browser ({e}); visit {url}"))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Sign in through the browser: loopback redirect + PKCE (RFC 8252). Stores the refresh token.
pub fn google_connect(core: &Core, client_id: &str, client_secret: &str) -> Result<Settings, String> {
    let (client_id, client_secret) = (client_id.trim(), client_secret.trim());
    let server = tiny_http::Server::http("127.0.0.1:0").map_err(es)?;
    let port = server.server_addr().to_ip().ok_or("no loopback port")?.port();
    let redirect = format!("http://127.0.0.1:{port}");
    let (verifier, state) = (crate::new_token(), crate::new_token());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()));
    let auth = tauri::Url::parse_with_params(
        "https://accounts.google.com/o/oauth2/v2/auth",
        [
            ("client_id", client_id),
            ("redirect_uri", redirect.as_str()),
            ("response_type", "code"),
            (
                "scope",
                "https://www.googleapis.com/auth/photospicker.mediaitems.readonly https://www.googleapis.com/auth/photoslibrary.appendonly",
            ),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("state", state.as_str()),
            ("access_type", "offline"),
            ("prompt", "consent"),
        ],
    )
    .map_err(es)?;
    open_browser(auth.as_str())?;
    let code = wait_for_code(&server, &state, "Google Photos")?;
    let tok = json_of(
        "Google sign-in",
        agent().post(GOOGLE_TOKEN).send_form([
            ("code", code.as_str()),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("redirect_uri", redirect.as_str()),
            ("grant_type", "authorization_code"),
            ("code_verifier", verifier.as_str()),
        ]),
    )?;
    let refresh = tok["refresh_token"].as_str().ok_or("Google returned no refresh token")?;
    ai::set_key(GOOGLE_KEY, &json!({"client_secret": client_secret, "refresh_token": refresh}).to_string())?;
    update_settings(core, |s| s.google_client_id = client_id.into())
}

/// Serve the OAuth redirect on the loopback listener and return the authorization code.
pub(crate) fn wait_for_code(server: &tiny_http::Server, state: &str, service: &str) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(300);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let Some(req) = server.recv_timeout(left).map_err(es)? else { break };
        let url = tauri::Url::parse(&format!("http://127.0.0.1{}", req.url())).map_err(es)?;
        let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
        if q.get("state").map(String::as_str) != Some(state) {
            let _ = req.respond(tiny_http::Response::empty(404)); // favicon, stray or forged requests
            continue;
        }
        let res = match (q.get("code"), q.get("error")) {
            (Some(code), _) => Ok(code.clone()),
            (_, err) => Err(format!("{service} sign-in failed: {}", err.map_or("no code returned", String::as_str))),
        };
        let page = if res.is_ok() { format!("Optixel Studio is connected to {service}.") } else { format!("{service} sign-in did not complete.") };
        let ct = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/plain; charset=utf-8"[..]).expect("static header");
        let nosniff = tiny_http::Header::from_bytes(&b"X-Content-Type-Options"[..], &b"nosniff"[..]).expect("static header");
        let _ = req.respond(
            tiny_http::Response::from_string(format!("{page} You can close this tab."))
                .with_header(ct)
                .with_header(nosniff),
        );
        return res;
    }
    Err(format!("timed out waiting for {service} sign-in"))
}

pub(crate) fn google_access_token(core: &Core) -> Result<String, String> {
    let client_id = core.settings.lock().unwrap().google_client_id.clone();
    let saved: Value = ai::key(GOOGLE_KEY)
        .filter(|_| !client_id.is_empty())
        .and_then(|s| serde_json::from_str(&s).ok())
        .ok_or("Google Photos is not connected")?;
    let tok = json_of(
        "Google sign-in",
        agent().post(GOOGLE_TOKEN).send_form([
            ("client_id", client_id.as_str()),
            ("client_secret", saved["client_secret"].as_str().unwrap_or("")),
            ("refresh_token", saved["refresh_token"].as_str().unwrap_or("")),
            ("grant_type", "refresh_token"),
        ]),
    )?;
    tok["access_token"].as_str().map(String::from).ok_or_else(|| "Google returned no access token".into())
}

/// Open the Google Photos picker in the browser, wait for the user's choice, then
/// download and import the picked photos.
pub fn google_import(core: &Arc<Core>) -> Result<Value, String> {
    let bearer = format!("Bearer {}", google_access_token(core)?);
    let agent = agent();
    let session = json_of(
        "Google Photos",
        agent.post(&format!("{PICKER}/sessions")).header("Authorization", &bearer).send_json(json!({})),
    )?;
    let id = session["id"].as_str().ok_or("Google Photos did not start a picking session")?;
    let res = (|| {
        // `open` would also launch a local path, so only hand it a web link.
        let picker = session["pickerUri"].as_str().filter(|u| u.starts_with("https://")).ok_or("Google Photos returned no picker link")?;
        open_browser(&format!("{picker}/autoclose"))?;
        // Durations arrive as "3.5s"; clamp so a bad value cannot stall or panic.
        let secs = |v: &Value| v.as_str().and_then(|s| s.trim_end_matches('s').parse::<f64>().ok()).map(|s| s.max(0.0).min(7200.0));
        let deadline = Instant::now() + Duration::from_secs_f64(secs(&session["pollingConfig"]["timeoutIn"]).unwrap_or(1800.0));
        let mut s = session.clone();
        while s["mediaItemsSet"] != true {
            if Instant::now() > deadline {
                return Err("timed out waiting for photos to be picked in Google Photos".to_string());
            }
            std::thread::sleep(Duration::from_secs_f64(secs(&s["pollingConfig"]["pollInterval"]).unwrap_or(5.0).clamp(1.0, 30.0)));
            s = json_of("Google Photos", agent.get(&format!("{PICKER}/sessions/{id}")).header("Authorization", &bearer).call())?;
        }
        let (mut items, mut picked, mut token) = (vec![], 0, String::new());
        loop {
            let mut req = agent
                .get(&format!("{PICKER}/mediaItems"))
                .header("Authorization", &bearer)
                .query("sessionId", id)
                .query("pageSize", "100");
            if !token.is_empty() {
                req = req.query("pageToken", &token);
            }
            let page = json_of("Google Photos", req.call())?;
            for m in page["mediaItems"].as_array().into_iter().flatten() {
                picked += 1;
                if let (true, Some(mid), Some(base)) = (m["type"] == "PHOTO", m["id"].as_str(), m["mediaFile"]["baseUrl"].as_str()) {
                    if !is_https_url(base) {
                        continue;
                    }
                    let name = m["mediaFile"]["filename"].as_str().unwrap_or_default();
                    items.push(Item { id: mid.into(), name: name.into(), url: format!("{base}=d") });
                }
            }
            match page["nextPageToken"].as_str() {
                Some(t) if !t.is_empty() => token = t.into(),
                _ => break,
            }
        }
        fetch_and_import(core, &["Google Photos"], picked - items.len(), items, ("Authorization", &bearer))
    })();
    let _ = agent.delete(&format!("{PICKER}/sessions/{id}")).header("Authorization", &bearer).call();
    res
}

// ---------------------------------------------------------------------------
// Google Photos Embedded WebView (no API key required)
// ---------------------------------------------------------------------------

fn is_allowed_google_https_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h == "google.com"
        || h.ends_with(".google.com")
        || h == "googleusercontent.com"
        || h.ends_with(".googleusercontent.com")
        || h == "gstatic.com"
        || h.ends_with(".gstatic.com")
        || h == "googleapis.com"
        || h.ends_with(".googleapis.com")
        || h == "accounts.youtube.com"
}

/// Only allow Google Photos / Google Auth HTTPS pages (plus `about:blank` and same-origin `blob:` downloads)
/// inside the external WebView.
pub(crate) fn is_allowed_google_webview_url(url: &tauri::Url) -> bool {
    if url.as_str() == "about:blank" {
        return true;
    }
    if url.scheme() == "blob" {
        let Some(inner_str) = url.as_str().strip_prefix("blob:") else {
            return false;
        };
        let Ok(inner) = tauri::Url::parse(inner_str) else {
            return false;
        };
        return inner.scheme() == "https" && inner.host_str().is_some_and(is_allowed_google_https_host);
    }
    url.scheme() == "https" && url.host_str().is_some_and(is_allowed_google_https_host)
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct GoogleWebviewState {
    pub open: bool,
    pub visible: bool,
    /// `"docked"` (child WebView in Library) | `"window"` (floating WebviewWindow)
    pub mode: String,
    pub url: String,
    pub title: String,
    pub album: Option<String>,
    pub section: String,
}

static GOOGLE_WEBVIEW_STATE: OnceLock<Mutex<GoogleWebviewState>> = OnceLock::new();

fn webview_state_lock() -> &'static Mutex<GoogleWebviewState> {
    GOOGLE_WEBVIEW_STATE.get_or_init(|| Mutex::new(GoogleWebviewState {
        mode: "docked".into(),
        section: "photos".into(),
        ..Default::default()
    }))
}

pub(crate) fn parse_google_webview_context(url: &str, title: &str) -> (String, Option<String>) {
    let raw_path = tauri::Url::parse(url)
        .map(|u| u.path().to_string())
        .unwrap_or_default();
    let mut path = raw_path.as_str();
    if let Some(rest) = path.strip_prefix("/u/") {
        if let Some(idx) = rest.find('/') {
            let prefix = &rest[..idx];
            if !prefix.is_empty() && prefix.chars().all(|c| c.is_ascii_digit()) {
                path = &rest[idx..];
            }
        }
    }
    if path.starts_with("/album/") || path.starts_with("/share/") {
        let mut cleaned = title.trim();
        for suffix in [" - Google Photos", " – Google Photos", " — Google Photos"] {
            if let Some(stripped) = cleaned.strip_suffix(suffix) {
                cleaned = stripped.trim();
                break;
            }
        }
        let lower = cleaned.to_ascii_lowercase();
        let is_generic = cleaned.is_empty()
            || matches!(
                lower.as_str(),
                "google photos" | "photos" | "albums" | "favorites" | "search" | "explore" | "sign in" | "loading" | "untitled"
            );
        let album = if is_generic {
            None
        } else {
            let s = safe_name(cleaned);
            if s.is_empty() || s == "untitled" { None } else { Some(s) }
        };
        return ("album".into(), album);
    }
    if path.starts_with("/favorites") {
        return ("favorites".into(), None);
    }
    if path.starts_with("/albums") {
        return ("albums".into(), None);
    }
    if path.starts_with("/search/_tra_") {
        return ("recent".into(), None);
    }
    if path.starts_with("/search") {
        return ("search".into(), None);
    }
    if path.is_empty() || path == "/" || path.starts_with("/photo/") {
        return ("photos".into(), None);
    }
    ("other".into(), None)
}

pub(crate) fn encode_url_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub(crate) fn build_google_webview_url(target: &str, query: Option<&str>) -> Result<tauri::Url, String> {
    let raw = match target {
        "photos" => GOOGLE_PHOTOS_WEB_URL.to_string(),
        "favorites" => "https://photos.google.com/favorites".to_string(),
        "albums" => "https://photos.google.com/albums".to_string(),
        "recent" => "https://photos.google.com/search/_tra_".to_string(),
        "search" => {
            let q = query.unwrap_or("").trim();
            if q.is_empty() {
                "https://photos.google.com/search".to_string()
            } else {
                format!("https://photos.google.com/search/{}", encode_url_path_segment(q))
            }
        }
        _ => return Err(format!("unknown Google Photos view '{target}'")),
    };
    let parsed = tauri::Url::parse(&raw).map_err(es)?;
    if !is_allowed_google_webview_url(&parsed) {
        return Err("disallowed Google Photos URL".into());
    }
    Ok(parsed)
}

fn update_webview_state(
    core: &Core,
    open: bool,
    visible: bool,
    mode: &str,
    url: String,
    title: String,
) -> GoogleWebviewState {
    let (section, album) = if open {
        parse_google_webview_context(&url, &title)
    } else {
        ("photos".into(), None)
    };
    let next = GoogleWebviewState {
        open,
        visible,
        mode: mode.into(),
        url,
        title,
        album,
        section,
    };
    {
        let mut st = webview_state_lock().lock().unwrap_or_else(|e| e.into_inner());
        *st = next.clone();
    }
    core.emit("google-webview-state", json!(next));
    next
}

fn active_google_webview(app: &AppHandle) -> Option<(Webview, &'static str)> {
    if let Some(wv) = app.get_webview(GOOGLE_WEBVIEW_CHILD_LABEL) {
        Some((wv, "docked"))
    } else if let Some(wv) = app.get_webview(GOOGLE_WEBVIEW_LABEL) {
        Some((wv, "window"))
    } else {
        None
    }
}

static GOOGLE_WEBVIEW_DEVELOP_NEXT: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn develop_next_lock() -> &'static Mutex<Option<Instant>> {
    GOOGLE_WEBVIEW_DEVELOP_NEXT.get_or_init(|| Mutex::new(None))
}

pub(crate) fn is_google_download_url(url: &tauri::Url) -> bool {
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower_host = host.to_ascii_lowercase();
    if lower_host == "googleusercontent.com" || lower_host.ends_with(".googleusercontent.com") {
        return true;
    }
    if lower_host == "photos.google.com" {
        let path_lower = url.path().to_ascii_lowercase();
        let query_lower = url.query().unwrap_or("").to_ascii_lowercase();
        return path_lower.contains("download") || query_lower.contains("download") || url.as_str().contains("=d");
    }
    false
}

fn make_google_new_window_handler<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> impl Fn(tauri::Url, tauri::webview::NewWindowFeatures) -> NewWindowResponse<R> + Send + 'static
{
    move |url, _features| {
        if is_google_download_url(&url) {
            let app_bg = app.clone();
            let url_str = url.to_string();
            std::thread::spawn(move || {
                let Some((wv, _)) = (if let Some(w) = app_bg.get_webview(GOOGLE_WEBVIEW_CHILD_LABEL) {
                    Some((w, "docked"))
                } else {
                    app_bg.get_webview(GOOGLE_WEBVIEW_LABEL).map(|w| (w, "window"))
                }) else {
                    return;
                };
                if let Ok(encoded) = serde_json::to_string(&url_str) {
                    let js = format!(
                        r#"(function(u){{
                            try {{
                                var parsed = new URL(u);
                                if (/^lh\d+\.googleusercontent\.com$/i.test(parsed.hostname)) {{
                                    var clean = u.split('?')[0].replace(/=[^=/]+$/, '');
                                    var seg = (clean.split('/').pop() || '').replace(/[^a-zA-Z0-9]/g, '');
                                    var stem = 'GPhoto_' + (seg.slice(-12) || String(Date.now()));
                                    fetch(u, {{ credentials: 'include' }}).catch(function(){{
                                        return fetch(u, {{ mode: 'cors', credentials: 'omit' }});
                                    }}).then(function(r){{
                                        if (!r || !r.ok) throw new Error('HTTP ' + (r ? r.status : 0));
                                        var ct = (r.headers.get('content-type') || '').toLowerCase();
                                        return r.blob().then(function(b){{ return {{ b: b, ct: ct }}; }});
                                    }}).then(function(res){{
                                        var ext = res.ct.indexOf('png') >= 0 ? 'png' : res.ct.indexOf('webp') >= 0 ? 'webp' : res.ct.indexOf('tiff') >= 0 ? 'tif' : res.ct.indexOf('avif') >= 0 ? 'avif' : 'jpg';
                                        var bu = URL.createObjectURL(res.b);
                                        var a = document.createElement('a');
                                        a.href = bu;
                                        a.download = stem + '.' + ext;
                                        a.style.display = 'none';
                                        document.body.appendChild(a);
                                        a.click();
                                        setTimeout(function(){{ a.remove(); URL.revokeObjectURL(bu); }}, 60000);
                                    }}).catch(function(){{
                                        var f = document.createElement('iframe');
                                        f.style.display = 'none';
                                        f.src = u;
                                        document.body.appendChild(f);
                                        setTimeout(function(){{ f.remove(); }}, 30000);
                                    }});
                                    return;
                                }}
                            }} catch (_e) {{}}
                            var f = document.createElement('iframe');
                            f.style.display = 'none';
                            f.src = u;
                            document.body.appendChild(f);
                            setTimeout(function(){{ f.remove(); }}, 30000);
                        }})({encoded});"#
                    );
                    let _ = wv.eval(&js);
                }
            });
            return NewWindowResponse::Deny;
        }
        if is_allowed_google_webview_url(&url) {
            NewWindowResponse::Allow
        } else {
            if url.scheme() == "https" {
                let _ = open_browser(url.as_str());
            }
            NewWindowResponse::Deny
        }
    }
}

fn make_google_download_handler(
    core_dl: Arc<Core>,
) -> impl Fn(Webview, DownloadEvent<'_>) -> bool + Send + Sync + 'static {
    let pending: Arc<Mutex<HashMap<String, VecDeque<(PathBuf, Option<String>, bool)>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    move |_webview, event| match event {
        DownloadEvent::Requested { url, destination } => {
            let staging_dir = core_dl
                .dir()
                .join("remote")
                .join("Google Photos")
                .join(".webview-staging");
            if fs::create_dir_all(&staging_dir).is_err() {
                return false;
            }
            let raw_name = destination
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("google_photo");
            let clean_name = safe_name(raw_name);
            let staged_path = unique_path_in(&staging_dir, &clean_name);
            let album = webview_state_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .album
                .clone();
            let open_in_develop = {
                let mut guard = develop_next_lock().lock().unwrap_or_else(|e| e.into_inner());
                let valid = guard.is_some_and(|exp| Instant::now() <= exp);
                if !valid {
                    *guard = None;
                }
                valid
            };
            *destination = staged_path.clone();
            pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(url.as_str().to_string())
                .or_default()
                .push_back((staged_path, album.clone(), open_in_develop));
            core_dl.emit(
                "google-webview-status",
                json!({
                    "phase": "downloading",
                    "filename": clean_name,
                    "album": album,
                    "open_in_develop": open_in_develop
                }),
            );
            true
        }
        DownloadEvent::Finished { url, path, success } => {
            let queued = pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(url.as_str())
                .and_then(|q| q.pop_front());
            let (staged, album, open_in_develop) = match queued {
                Some((qpath, qalbum, qdev)) => (
                    path.filter(|p| !p.as_os_str().is_empty()).or(Some(qpath)),
                    qalbum,
                    qdev,
                ),
                None => (path.filter(|p| !p.as_os_str().is_empty()), None, false),
            };
            if !success {
                if let Some(p) = &staged {
                    let _ = fs::remove_file(p);
                }
                core_dl.emit(
                    "google-webview-status",
                    json!({"phase": "error", "message": "Google Photos download did not finish"}),
                );
                return true;
            }
            if let Some(staged_path) = staged {
                let core_bg = Arc::clone(&core_dl);
                std::thread::spawn(move || {
                    match ingest_google_webview_download(
                        &core_bg,
                        &staged_path,
                        album.as_deref(),
                        open_in_develop,
                    ) {
                        Ok(summary) => core_bg.emit("google-webview-imported", summary),
                        Err(e) => core_bg.emit(
                            "remote-error",
                            json!(format!("Google Photos import failed: {e}")),
                        ),
                    }
                });
            }
            true
        }
        _ => true,
    }
}

pub fn google_webview_close(core: &Core, app: &AppHandle) {
    if let Some(wv) = app.get_webview(GOOGLE_WEBVIEW_CHILD_LABEL) {
        let _ = wv.close();
    }
    if let Some(win) = app.get_webview_window(GOOGLE_WEBVIEW_LABEL) {
        let _ = win.close();
    }
    update_webview_state(core, false, false, "docked", String::new(), String::new());
}

pub fn google_webview_connect(core: &Arc<Core>, _app: &AppHandle) -> Result<Settings, String> {
    update_settings(core, |s| s.google_webview_enabled = true)
}

pub fn google_webview_open(core: &Arc<Core>, app: &AppHandle) -> Result<(), String> {
    google_webview_open_at(core, app, None)
}

pub fn google_webview_dock(
    core: &Arc<Core>,
    app: &AppHandle,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    target_url: Option<tauri::Url>,
) -> Result<GoogleWebviewState, String> {
    if !x.is_finite() || !y.is_finite() || !width.is_finite() || !height.is_finite() {
        return Err("Invalid WebView bounds".into());
    }
    let x = x.clamp(0.0, 16384.0);
    let y = y.clamp(0.0, 16384.0);
    let width = width.clamp(200.0, 16384.0);
    let height = height.clamp(200.0, 16384.0);

    let float_url = app
        .get_webview_window(GOOGLE_WEBVIEW_LABEL)
        .and_then(|win| {
            let u = win.url().ok().filter(|u| is_allowed_google_webview_url(u));
            let _ = win.close();
            u
        });

    if let Some(wv) = app.get_webview(GOOGLE_WEBVIEW_CHILD_LABEL) {
        if let Some(u) = target_url {
            wv.navigate(u).map_err(es)?;
        } else if let Some(u) = float_url {
            wv.navigate(u).map_err(es)?;
        }
        wv.set_bounds(Rect {
            position: LogicalPosition::new(x, y).into(),
            size: LogicalSize::new(width, height).into(),
        })
        .map_err(es)?;
        wv.show().map_err(es)?;
        let cur_url = wv.url().map(|u| u.to_string()).unwrap_or_default();
        let cur_title = webview_state_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .title
            .clone();
        return Ok(update_webview_state(core, true, true, "docked", cur_url, cur_title));
    }

    let url = match target_url.or(float_url) {
        Some(u) => u,
        None => tauri::Url::parse(GOOGLE_PHOTOS_WEB_URL).map_err(es)?,
    };
    let start_url_str = url.to_string();
    let main_win = app.get_window("main").ok_or("Main window not found")?;

    let core_load = Arc::clone(core);
    let core_title = Arc::clone(core);
    let builder = WebviewBuilder::new(GOOGLE_WEBVIEW_CHILD_LABEL, WebviewUrl::External(url))
        .user_agent(GOOGLE_WEBVIEW_USER_AGENT)
        .disable_drag_drop_handler();

    #[cfg(target_os = "macos")]
    let builder = builder.data_store_identifier(GOOGLE_WEBVIEW_DATA_STORE_ID);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.data_directory(core.dir().join("webview").join("google-photos"));

    let dl_handler = make_google_download_handler(Arc::clone(core));
    let nw_handler = make_google_new_window_handler(app.clone());
    let builder = builder
        .on_navigation(|url| {
            if is_allowed_google_webview_url(url) {
                true
            } else {
                if url.scheme() == "https" {
                    let _ = open_browser(url.as_str());
                }
                false
            }
        })
        .on_new_window(nw_handler)
        .on_page_load(move |wv, _payload| {
            let cur_url = wv.url().map(|u| u.to_string()).unwrap_or_default();
            let (prev_title, cur_vis) = {
                let st = webview_state_lock().lock().unwrap_or_else(|e| e.into_inner());
                let t = if st.url == cur_url { st.title.clone() } else { String::new() };
                (t, st.visible)
            };
            update_webview_state(&core_load, true, cur_vis, "docked", cur_url, prev_title);
        })
        .on_document_title_changed(move |wv, title| {
            let cur_url = wv.url().map(|u| u.to_string()).unwrap_or_default();
            let cur_vis = webview_state_lock()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .visible;
            update_webview_state(&core_title, true, cur_vis, "docked", cur_url, title);
        })
        .on_download(dl_handler);

    main_win
        .add_child(builder, LogicalPosition::new(x, y), LogicalSize::new(width, height))
        .map_err(es)?;

    Ok(update_webview_state(
        core,
        true,
        true,
        "docked",
        start_url_str,
        String::new(),
    ))
}

pub fn google_webview_set_bounds(
    app: &AppHandle,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<(), String> {
    if !x.is_finite() || !y.is_finite() || !width.is_finite() || !height.is_finite() {
        return Err("Invalid WebView bounds".into());
    }
    if let Some(wv) = app.get_webview(GOOGLE_WEBVIEW_CHILD_LABEL) {
        if width < 40.0 || height < 40.0 {
            let _ = wv.hide();
            return Ok(());
        }
        wv.set_bounds(Rect {
            position: LogicalPosition::new(x.clamp(0.0, 16384.0), y.clamp(0.0, 16384.0)).into(),
            size: LogicalSize::new(width.clamp(40.0, 16384.0), height.clamp(40.0, 16384.0)).into(),
        })
        .map_err(es)?;
    }
    Ok(())
}

pub fn google_webview_set_visible(core: &Core, app: &AppHandle, visible: bool) -> Result<(), String> {
    if let Some(wv) = app.get_webview(GOOGLE_WEBVIEW_CHILD_LABEL) {
        if visible {
            wv.show().map_err(es)?;
        } else {
            wv.hide().map_err(es)?;
        }
        let next = {
            let mut st = webview_state_lock().lock().unwrap_or_else(|e| e.into_inner());
            st.open = true;
            st.visible = visible;
            st.mode = "docked".into();
            st.clone()
        };
        core.emit("google-webview-state", json!(next));
    }
    Ok(())
}

pub fn google_webview_undock(core: &Arc<Core>, app: &AppHandle) -> Result<GoogleWebviewState, String> {
    let cur_url = app.get_webview(GOOGLE_WEBVIEW_CHILD_LABEL).and_then(|wv| {
        let u = wv.url().ok().filter(|u| is_allowed_google_webview_url(u));
        let _ = wv.close();
        u
    });
    google_webview_open_at(core, app, cur_url)?;
    Ok(google_webview_state(app))
}

fn google_webview_open_at(core: &Arc<Core>, app: &AppHandle, initial_url: Option<tauri::Url>) -> Result<(), String> {
    if let Some(win) = app.get_webview_window(GOOGLE_WEBVIEW_LABEL) {
        if let Some(u) = initial_url {
            win.navigate(u).map_err(es)?;
        }
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        let cur_url = win.url().map(|u| u.to_string()).unwrap_or_default();
        let cur_title = webview_state_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .title
            .clone();
        update_webview_state(core, true, true, "window", cur_url, cur_title);
        return Ok(());
    }
    let url = match initial_url {
        Some(u) => u,
        None => tauri::Url::parse(GOOGLE_PHOTOS_WEB_URL).map_err(es)?,
    };
    let start_url_str = url.to_string();
    let core_load = Arc::clone(core);
    let core_title = Arc::clone(core);
    let core_close = Arc::clone(core);

    let builder = WebviewWindowBuilder::new(app, GOOGLE_WEBVIEW_LABEL, WebviewUrl::External(url))
        .title("Google Photos (Experimental) — Optixel Studio")
        .inner_size(1200.0, 820.0)
        .min_inner_size(760.0, 520.0)
        .center()
        .user_agent(GOOGLE_WEBVIEW_USER_AGENT)
        .disable_drag_drop_handler();

    #[cfg(target_os = "macos")]
    let builder = builder.data_store_identifier(GOOGLE_WEBVIEW_DATA_STORE_ID);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.data_directory(core.dir().join("webview").join("google-photos"));

    let dl_handler = make_google_download_handler(Arc::clone(core));
    let nw_handler = make_google_new_window_handler(app.clone());
    let win = builder
        .on_navigation(|url| {
            if is_allowed_google_webview_url(url) {
                true
            } else {
                if url.scheme() == "https" {
                    let _ = open_browser(url.as_str());
                }
                false
            }
        })
        .on_new_window(nw_handler)
        .on_page_load(move |win, _payload| {
            let cur_url = win.url().map(|u| u.to_string()).unwrap_or_default();
            let prev_title = {
                let st = webview_state_lock().lock().unwrap_or_else(|e| e.into_inner());
                if st.url == cur_url { st.title.clone() } else { String::new() }
            };
            update_webview_state(&core_load, true, true, "window", cur_url, prev_title);
        })
        .on_document_title_changed(move |win, title| {
            let cur_url = win.url().map(|u| u.to_string()).unwrap_or_default();
            update_webview_state(&core_title, true, true, "window", cur_url, title);
        })
        .on_download(dl_handler)
        .build()
        .map_err(es)?;

    update_webview_state(core, true, true, "window", start_url_str, String::new());
    win.on_window_event(move |ev| {
        if matches!(ev, tauri::WindowEvent::Destroyed) {
            update_webview_state(&core_close, false, false, "docked", String::new(), String::new());
        }
    });
    Ok(())
}

pub fn google_webview_state(app: &AppHandle) -> GoogleWebviewState {
    let active = active_google_webview(app);
    let mut st = webview_state_lock().lock().unwrap_or_else(|e| e.into_inner());
    match active {
        Some((_, mode)) => {
            st.open = true;
            st.mode = mode.into();
        }
        None => {
            st.open = false;
            st.visible = false;
            st.mode = "docked".into();
            st.url.clear();
            st.title.clear();
            st.album = None;
            st.section = "photos".into();
        }
    }
    st.clone()
}

pub fn google_webview_navigate(
    core: &Arc<Core>,
    app: &AppHandle,
    target: &str,
    query: Option<&str>,
) -> Result<GoogleWebviewState, String> {
    let url = build_google_webview_url(target, query)?;
    let url_str = url.to_string();
    if let Some(wv) = app.get_webview(GOOGLE_WEBVIEW_CHILD_LABEL) {
        wv.navigate(url).map_err(es)?;
        let _ = wv.show();
        return Ok(update_webview_state(core, true, true, "docked", url_str, String::new()));
    }
    google_webview_open_at(core, app, Some(url))?;
    Ok(update_webview_state(core, true, true, "window", url_str, String::new()))
}

pub fn google_webview_trigger_download(app: &AppHandle, open_in_develop: bool) -> Result<(), String> {
    let (wv, mode) = active_google_webview(app).ok_or(
        "Open the Google Photos WebView first, select photos or open an album, then click Import or Develop.",
    )?;
    let cur_url = wv
        .url()
        .map_err(|_| "Navigate to photos.google.com before importing.".to_string())?;
    if cur_url.scheme() != "https" || cur_url.host_str() != Some("photos.google.com") {
        return Err("Navigate to photos.google.com before importing.".into());
    }
    *develop_next_lock().lock().unwrap_or_else(|e| e.into_inner()) = if open_in_develop {
        Some(Instant::now() + Duration::from_secs(20))
    } else {
        None
    };
    if mode == "window" {
        if let Some(win) = app.get_webview_window(GOOGLE_WEBVIEW_LABEL) {
            let _ = win.unminimize();
            let _ = win.show();
        }
    } else {
        let _ = wv.show();
    }
    let _ = wv.set_focus();
    let mode_flag = if open_in_develop { "true" } else { "false" };
    let script = format!(
        r#"(function(forDevelop){{
            function showToast(msg) {{
                try {{
                    var old = document.getElementById('optixel-gp-toast');
                    if (old) old.remove();
                    var el = document.createElement('div');
                    el.id = 'optixel-gp-toast';
                    el.textContent = msg;
                    el.style.cssText = 'position:fixed;top:14px;left:50%;transform:translateX(-50%);z-index:2147483647;background:rgba(15,23,42,0.92);color:#f8fafc;border:1px solid rgba(56,189,248,0.45);padding:7px 14px;border-radius:999px;font:500 12px/1.3 -apple-system,BlinkMacSystemFont,sans-serif;box-shadow:0 8px 24px rgba(0,0,0,0.35);pointer-events:none;';
                    document.body.appendChild(el);
                    setTimeout(function(){{ if (el && el.parentNode) el.remove(); }}, 3600);
                }} catch (_e) {{}}
            }}

            function toFullRes(raw) {{
                if (!raw || typeof raw !== 'string') return null;
                if (raw.indexOf('/a/') !== -1 || raw.indexOf('/a-/') !== -1) return null;
                if (/=s(?:32|40|48|64|72|96)-/.test(raw)) return null;
                if (!/^https:\/\/(?:lh\d+\.googleusercontent\.com|[^/]+\.usercontent\.google\.com)\//i.test(raw)) return null;
                var qIdx = raw.indexOf('?');
                var clean = qIdx >= 0 ? raw.slice(0, qIdx) : raw;
                var base = clean.replace(/=[^=/]+$/, '');
                var seg = (base.split('/').pop() || '').replace(/[^a-zA-Z0-9]/g, '');
                var stem = 'GPhoto_' + (seg.slice(-12) || String(Date.now()));
                return {{ base: base, stem: stem }};
            }}

            function extractBgUrl(el) {{
                try {{
                    var bg = (el.style && el.style.backgroundImage) || getComputedStyle(el).backgroundImage || '';
                    var m = bg.match(/url\(["']?(https:\/\/(?:lh\d+\.googleusercontent\.com|[^/]+\.usercontent\.google\.com)\/[^"')]+)["']?\)/i);
                    return m ? m[1] : null;
                }} catch (_e) {{ return null; }}
            }}

            function extFromType(ct) {{
                ct = (ct || '').toLowerCase();
                if (ct.indexOf('png') >= 0) return 'png';
                if (ct.indexOf('webp') >= 0) return 'webp';
                if (ct.indexOf('tiff') >= 0) return 'tif';
                if (ct.indexOf('avif') >= 0) return 'avif';
                return 'jpg';
            }}

            async function downloadImageAsBlob(info) {{
                var candidates = [
                    [info.base + '=d', {{ mode: 'cors', credentials: 'omit' }}],
                    [info.base + '=d', {{ credentials: 'include' }}],
                    [info.base + '=s0', {{ mode: 'cors', credentials: 'omit' }}],
                    [info.base + '=s0', {{ credentials: 'include' }}]
                ];
                for (var i = 0; i < candidates.length; i++) {{
                    try {{
                        var res = await fetch(candidates[i][0], candidates[i][1]);
                        if (res && res.ok) {{
                            var ct = (res.headers.get('content-type') || '').toLowerCase();
                            if (!ct || ct.indexOf('image/') === 0 || ct.indexOf('application/octet-stream') === 0) {{
                                var blob = await res.blob();
                                if (blob && blob.size > 0) {{
                                    var ext = extFromType(ct || blob.type);
                                    var blobUrl = URL.createObjectURL(blob);
                                    var a = document.createElement('a');
                                    a.href = blobUrl;
                                    a.download = info.stem + '.' + ext;
                                    a.style.display = 'none';
                                    document.body.appendChild(a);
                                    a.click();
                                    setTimeout(function() {{
                                        a.remove();
                                        URL.revokeObjectURL(blobUrl);
                                    }}, 60000);
                                    return true;
                                }}
                            }}
                        }}
                    }} catch (_e) {{}}
                }}
                return false;
            }}

            function collectPhotos() {{
                var seen = Object.create(null);
                var items = [];
                function addInfo(info) {{
                    if (info && !seen[info.base]) {{
                        seen[info.base] = true;
                        items.push(info);
                    }}
                }}

                var checked = document.querySelectorAll('[role="checkbox"][aria-checked="true"]');
                for (var i = 0; i < checked.length; i++) {{
                    var cur = checked[i];
                    var tile = null;
                    for (var depth = 0; depth < 7 && cur && cur !== document.body; depth++) {{
                        if (cur.querySelectorAll('[role="checkbox"]').length > 1) break;
                        tile = cur;
                        cur = cur.parentElement;
                    }}
                    if (!tile) continue;
                    var imgs = tile.querySelectorAll('img');
                    var picked = null;
                    for (var j = 0; j < imgs.length; j++) {{
                        var r = imgs[j].getBoundingClientRect();
                        if (r.width >= 40 && r.height >= 40) {{
                            var info = toFullRes(imgs[j].currentSrc || imgs[j].src);
                            if (info) {{ picked = info; break; }}
                        }}
                    }}
                    if (!picked) {{
                        var bgNodes = [tile].concat(Array.prototype.slice.call(tile.querySelectorAll('[style*="googleusercontent"], [style*="usercontent.google.com"]')));
                        for (var k = 0; k < bgNodes.length; k++) {{
                            var bgUrl = extractBgUrl(bgNodes[k]);
                            var info2 = toFullRes(bgUrl);
                            if (info2) {{ picked = info2; break; }}
                        }}
                    }}
                    addInfo(picked);
                }}
                if (items.length > 0) return items;

                var isPhotoRoute = location.pathname.indexOf('/photo/') !== -1;
                var allImgs = document.querySelectorAll('img');
                var best = null;
                var bestArea = 0;
                for (var m = 0; m < allImgs.length; m++) {{
                    var im = allImgs[m];
                    var rect = im.getBoundingClientRect();
                    if (rect.width < 150 || rect.height < 150) continue;
                    if (rect.bottom <= 0 || rect.right <= 0 || rect.top >= window.innerHeight || rect.left >= window.innerWidth) continue;
                    var st = getComputedStyle(im);
                    if (st.visibility === 'hidden' || st.opacity === '0') continue;
                    var isLightbox = isPhotoRoute || (rect.width >= window.innerWidth * 0.45 && rect.height >= window.innerHeight * 0.45);
                    if (!isLightbox) continue;
                    var cand = toFullRes(im.currentSrc || im.src);
                    if (!cand) continue;
                    var area = rect.width * rect.height;
                    if (area > bestArea) {{
                        bestArea = area;
                        best = cand;
                    }}
                }}
                addInfo(best);
                return items;
            }}

            function dispatchShiftD() {{
                var ae = document.activeElement;
                if (ae && (ae.tagName === 'INPUT' || ae.tagName === 'TEXTAREA' || ae.isContentEditable)) {{ ae.blur(); }}
                var target = document.body || document.documentElement;
                if (!target) return;
                ['keydown', 'keypress', 'keyup'].forEach(function(type) {{
                    var ev = new KeyboardEvent(type, {{
                        key: 'D',
                        code: 'KeyD',
                        shiftKey: true,
                        bubbles: true,
                        cancelable: true
                    }});
                    try {{
                        Object.defineProperty(ev, 'keyCode', {{ get: function() {{ return 68; }} }});
                        Object.defineProperty(ev, 'which', {{ get: function() {{ return 68; }} }});
                        Object.defineProperty(ev, 'charCode', {{ get: function() {{ return 68; }} }});
                    }} catch (_e) {{}}
                    target.dispatchEvent(ev);
                }});
            }}

            async function tryClickGoogleDownload() {{
                var dlBtns = document.querySelectorAll('[aria-label="Download"], [data-tooltip="Download"]');
                for (var i = 0; i < dlBtns.length; i++) {{
                    var br = dlBtns[i].getBoundingClientRect();
                    if (br.width > 0 && br.height > 0) {{
                        dlBtns[i].click();
                        return true;
                    }}
                }}

                var moreBtns = document.querySelectorAll('[aria-label="More options"], [data-tooltip="More options"]');
                for (var j = 0; j < moreBtns.length; j++) {{
                    var mr = moreBtns[j].getBoundingClientRect();
                    if (mr.width > 0 && mr.height > 0) {{
                        moreBtns[j].click();
                        await new Promise(function(r) {{ setTimeout(r, 180); }});
                        var menuItems = document.querySelectorAll('[role="menuitem"]');
                        for (var k = 0; k < menuItems.length; k++) {{
                            var item = menuItems[k];
                            var ir = item.getBoundingClientRect();
                            if (ir.width <= 0 || ir.height <= 0) continue;
                            var txt = ((item.getAttribute('aria-label') || '') + ' ' + (item.textContent || '')).trim().toLowerCase();
                            if (txt.indexOf('download') !== -1) {{
                                item.click();
                                return true;
                            }}
                        }}
                    }}
                }}
                return false;
            }}

            (async function run() {{
                var photos = collectPhotos();
                if (photos.length > 0) {{
                    showToast((forDevelop ? 'Opening ' : 'Importing ') + photos.length + ' photo(s) ' + (forDevelop ? 'in Optixel Develop…' : 'into Optixel…'));
                    var okCount = 0;
                    for (var i = 0; i < photos.length; i++) {{
                        if (i > 0) await new Promise(function(r) {{ setTimeout(r, 180); }});
                        if (await downloadImageAsBlob(photos[i])) okCount++;
                    }}
                    if (okCount === 0) {{
                        if (!(await tryClickGoogleDownload())) dispatchShiftD();
                    }}
                    return;
                }}

                if (await tryClickGoogleDownload()) {{
                    showToast(forDevelop ? 'Downloading for Optixel Develop…' : 'Downloading into Optixel…');
                    return;
                }}

                if (location.pathname.indexOf('/album/') !== -1 || location.pathname.indexOf('/share/') !== -1) {{
                    showToast(forDevelop ? 'Downloading album for Optixel Develop…' : 'Downloading album into Optixel…');
                    dispatchShiftD();
                    return;
                }}

                showToast(forDevelop ? 'Open a photo or check photo(s) in Google Photos first' : 'Check photo(s) or open an album in Google Photos first');
            }})();
        }})({mode_flag});"#
    );
    wv.eval(&script).map_err(es)
}

pub fn google_webview_reload(app: &AppHandle) -> Result<(), String> {
    let (wv, _) = active_google_webview(app).ok_or("Google Photos WebView is not open")?;
    wv.reload().map_err(es)
}

pub fn google_webview_tile(core: &Arc<Core>, app: &AppHandle) -> Result<(), String> {
    if app.get_webview(GOOGLE_WEBVIEW_CHILD_LABEL).is_some() {
        google_webview_undock(core, app)?;
    } else {
        google_webview_open(core, app)?;
    }
    let main_win = app
        .get_window("main")
        .ok_or("Main window not found")?;
    let g_win = app
        .get_webview_window(GOOGLE_WEBVIEW_LABEL)
        .ok_or("Google Photos WebView not found")?;
    let monitor = main_win
        .current_monitor()
        .map_err(es)?
        .or(main_win.primary_monitor().map_err(es)?)
        .ok_or("No monitor detected")?;
    let work = monitor.work_area();
    let x = work.position.x;
    let y = work.position.y;
    let w = work.size.width;
    let h = work.size.height;
    let left_w = ((w as f64) * 0.56).round() as u32;
    let right_w = w.saturating_sub(left_w).max(400);

    let _ = main_win.unminimize();
    let _ = main_win.set_position(PhysicalPosition::new(x, y));
    let _ = main_win.set_size(PhysicalSize::new(left_w, h));

    let _ = g_win.unminimize();
    let _ = g_win.show();
    let _ = g_win.set_position(PhysicalPosition::new(x + left_w as i32, y));
    let _ = g_win.set_size(PhysicalSize::new(right_w, h));
    let _ = g_win.set_focus();
    Ok(())
}

pub fn google_webview_clear_session(core: &Core, app: &AppHandle) -> Result<(), String> {
    if let Some((wv, _)) = active_google_webview(app) {
        let res = wv.clear_all_browsing_data().map_err(es);
        let _ = wv.close();
        update_webview_state(core, false, false, "docked", String::new(), String::new());
        res?;
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        let blank = tauri::Url::parse("about:blank").map_err(es)?;
        let tmp = WebviewWindowBuilder::new(app, "google-photos-webview-clear", WebviewUrl::External(blank))
            .visible(false)
            .data_store_identifier(GOOGLE_WEBVIEW_DATA_STORE_ID)
            .build()
            .map_err(es)?;
        let res = tmp.clear_all_browsing_data().map_err(es);
        let _ = tmp.close();
        res?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        let dir = core.dir().join("webview").join("google-photos");
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(es)?;
        }
    }
    let _ = core;
    Ok(())
}

fn unique_path_in(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let p = Path::new(filename);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("photo");
    let ext = p.extension().and_then(|e| e.to_str());
    let mut n = 2usize;
    loop {
        let next_name = match ext {
            Some(e) if !e.is_empty() => format!("{stem}_{n}.{e}"),
            _ => format!("{stem}_{n}"),
        };
        let next = dir.join(next_name);
        if !next.exists() {
            return next;
        }
        n += 1;
    }
}

fn is_zip_file(path: &Path) -> bool {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
    {
        return true;
    }
    let mut buf = [0u8; 4];
    fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok()
        && &buf == b"PK\x03\x04"
}

fn infer_image_ext(path: &Path) -> Option<&'static str> {
    let mut f = fs::File::open(path).ok()?;
    let mut buf = [0u8; 64];
    let n = f.read(&mut buf).ok()?;
    match image::guess_format(&buf[..n]).ok()? {
        image::ImageFormat::Jpeg => Some("jpg"),
        image::ImageFormat::Png => Some("png"),
        image::ImageFormat::WebP => Some("webp"),
        image::ImageFormat::Tiff => Some("tif"),
        image::ImageFormat::Avif => Some("avif"),
        _ => None,
    }
}

fn move_or_dedup_into(src: &Path, dest_dir: &Path, filename: &str) -> Result<(PathBuf, bool), String> {
    let existing = dest_dir.join(filename);
    if existing.is_file() {
        if let (Ok(sm), Ok(dm)) = (fs::metadata(src), fs::metadata(&existing)) {
            if sm.len() == dm.len() {
                let _ = fs::remove_file(src);
                return Ok((existing, false));
            }
        }
    }
    let target = unique_path_in(dest_dir, filename);
    if fs::rename(src, &target).is_err() {
        fs::copy(src, &target).map_err(es)?;
        let _ = fs::remove_file(src);
    }
    Ok((target, true))
}

pub(crate) fn ingest_google_webview_download(
    core: &Arc<Core>,
    staged: &Path,
    album: Option<&str>,
    open_in_develop: bool,
) -> Result<Value, String> {
    let google_root = core.dir().join("remote").join("Google Photos");
    let staging_dir = google_root.join(".webview-staging");
    let album_clean = album
        .map(safe_name)
        .filter(|s| !s.is_empty() && s != "untitled");
    let dest_dir = match &album_clean {
        Some(a) => google_root.join(a),
        None => google_root.clone(),
    };
    fs::create_dir_all(&dest_dir).map_err(es)?;
    fs::create_dir_all(&staging_dir).map_err(es)?;
    let staging_canon = fs::canonicalize(&staging_dir).map_err(es)?;
    let staged_canon = fs::canonicalize(staged).map_err(es)?;
    if !staged_canon.starts_with(&staging_canon) {
        return Err("Refusing to ingest download outside staging directory".into());
    }

    let mut extracted = 0usize;
    let mut skipped = 0usize;
    let mut touched_paths: Vec<PathBuf> = Vec::new();

    if is_zip_file(&staged_canon) {
        let res = (|| -> Result<(), String> {
            let file = fs::File::open(&staged_canon).map_err(es)?;
            let mut archive = zip::ZipArchive::new(file).map_err(es)?;
            if archive.len() > MAX_ZIP_ENTRIES {
                return Err(format!(
                    "Archive contains too many entries ({} > {})",
                    archive.len(),
                    MAX_ZIP_ENTRIES
                ));
            }
            let mut total_bytes: u64 = 0;
            for i in 0..archive.len() {
                let mut entry = archive.by_index(i).map_err(es)?;
                if entry.is_dir() {
                    continue;
                }
                let entry_name = entry.name().map_err(es)?.to_string();
                if entry_name.starts_with("__MACOSX/") || entry_name.contains("/__MACOSX/") {
                    continue;
                }
                let Some(base) = Path::new(&entry_name).file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if base.starts_with("._") || base.starts_with('.') {
                    continue;
                }
                let clean = safe_name(base);
                if !develop::is_supported(Path::new(&clean)) {
                    skipped += 1;
                    continue;
                }
                let part = unique_path_in(&staging_dir, &format!("{clean}.part"));
                let write_res = (|| -> Result<u64, String> {
                    let mut out = fs::File::create(&part).map_err(es)?;
                    io::copy(&mut (&mut entry).take(MAX_ZIP_ENTRY_BYTES + 1), &mut out).map_err(es)
                })();
                match write_res {
                    Ok(n) if n <= MAX_ZIP_ENTRY_BYTES => {
                        total_bytes = total_bytes.saturating_add(n);
                        if total_bytes > MAX_ZIP_TOTAL_BYTES {
                            let _ = fs::remove_file(&part);
                            return Err("Archive total extracted size exceeds limit".into());
                        }
                        let (dest_path, placed) = move_or_dedup_into(&part, &dest_dir, &clean)?;
                        touched_paths.push(dest_path);
                        if placed {
                            extracted += 1;
                        }
                    }
                    _ => {
                        let _ = fs::remove_file(&part);
                        skipped += 1;
                    }
                }
            }
            Ok(())
        })();
        let _ = fs::remove_file(&staged_canon);
        res?;
    } else {
        let raw_name = staged_canon
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("google_photo");
        let clean = safe_name(raw_name);
        let final_name = if develop::is_supported(Path::new(&clean)) {
            clean
        } else if let Some(ext) = infer_image_ext(&staged_canon) {
            let stem = Path::new(&clean)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("google_photo");
            format!("{stem}.{ext}")
        } else {
            clean
        };
        if !develop::is_supported(Path::new(&final_name)) {
            let _ = fs::remove_file(&staged_canon);
            core.emit(
                "google-webview-status",
                json!({"phase": "skipped", "filename": final_name}),
            );
            return Ok(json!({
                "folder": dest_dir,
                "album": album_clean,
                "imported": 0,
                "skipped": 1,
                "extracted": 0,
                "ids": [],
                "open_in_develop": false,
            }));
        }
        let (dest_path, placed) = move_or_dedup_into(&staged_canon, &dest_dir, &final_name)?;
        touched_paths.push(dest_path);
        if placed {
            extracted += 1;
        }
    }

    let ids = catalog::import(core, &dest_dir, &|done, total| {
        core.emit(
            "import-progress",
            json!({"label": "Importing Google Photos", "done": done, "total": total}),
        );
    })?;
    let imported = ids.len();
    let mut photo_ids: Vec<i64> = Vec::new();
    if !touched_paths.is_empty() {
        let db = core.db();
        if let Ok(mut st) =
            db.prepare_cached("SELECT id FROM photos WHERE path = ? AND master_id IS NULL LIMIT 1")
        {
            for p in &touched_paths {
                let p_str = p.to_string_lossy();
                if let Ok(id) = st.query_row([p_str.as_ref()], |r| r.get::<_, i64>(0)) {
                    if !photo_ids.contains(&id) {
                        photo_ids.push(id);
                    }
                }
            }
        }
    }
    if photo_ids.is_empty() {
        photo_ids = ids.clone();
    }
    core.emit("catalog-changed", json!({}));
    crate::auto::after_import(core, ids, "cloud");

    Ok(json!({
        "folder": dest_dir,
        "album": album_clean,
        "imported": imported,
        "skipped": skipped,
        "extracted": extracted,
        "ids": photo_ids,
        "open_in_develop": open_in_develop,
    }))
}

// ---------------------------------------------------------------------------
// Apple iCloud Photos, Amazon Photos, Adobe Cloud Photos
// ---------------------------------------------------------------------------

fn copy_to_service_export(base_path: &Path, default_dest: &Path, file: &str) -> Result<String, String> {
    let source_path = Path::new(file);
    let name = file_name(file);
    if name.is_empty() {
        return Err("invalid export filename".into());
    }
    let export_dir = if base_path.as_os_str().is_empty() {
        default_dest.to_path_buf()
    } else if base_path.is_dir() {
        base_path.join("Optixel Exports")
    } else {
        base_path.parent().map(|p| p.join("Optixel Exports")).unwrap_or_else(|| default_dest.to_path_buf())
    };
    fs::create_dir_all(&export_dir).map_err(es)?;
    let dest_file = export_dir.join(&name);
    fs::copy(source_path, &dest_file).map_err(es)?;
    Ok(name)
}

fn scan_supported_photos(dir: &Path, max_depth: usize) -> Vec<PathBuf> {
    let mut results = Vec::new();
    scan_supported_photos_inner(dir, 0, max_depth, &mut results);
    results
}

fn scan_supported_photos_inner(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<PathBuf>) {
    if depth > max_depth {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.starts_with('.') && name != "derivatives" && name != "resources" {
                scan_supported_photos_inner(&path, depth + 1, max_depth, out);
            }
        } else if develop::is_supported(&path) {
            out.push(path);
        }
    }
}

fn sync_local_photos_into(
    core: &Arc<Core>,
    service_label: &str,
    src_dir: &Path,
    dest_subfolder: &str,
) -> Result<Value, String> {
    let dest = core.dir().join("remote").join(dest_subfolder);
    fs::create_dir_all(&dest).map_err(es)?;

    let scan_root = if src_dir.join("originals").is_dir() {
        src_dir.join("originals")
    } else if src_dir.join("Masters").is_dir() {
        src_dir.join("Masters")
    } else {
        src_dir.to_path_buf()
    };

    let files = scan_supported_photos(&scan_root, 6);
    let total = files.len();
    let mut skipped_count = 0;
    let mut failed_count = 0;

    let have: HashSet<String> = fs::read_dir(&dest)
        .map_err(es)?
        .flatten()
        .filter_map(|e| e.path().file_name().map(|s| s.to_string_lossy().into_owned()))
        .collect();

    for (i, file) in files.iter().enumerate() {
        let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if name.is_empty() {
            skipped_count += 1;
            continue;
        }

        if i % 10 == 0 || i + 1 == total {
            core.emit("import-progress", json!({
                "label": format!("Syncing {service_label}"),
                "done": i + 1,
                "total": total
            }));
        }

        let mut target_file = dest.join(&name);
        if have.contains(&name) || target_file.exists() {
            if fs::canonicalize(&target_file).ok() == fs::canonicalize(file).ok() {
                skipped_count += 1;
                continue;
            }
            let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("photo");
            let ext_str = file.extension().and_then(|e| e.to_str()).unwrap_or("jpg");
            let hash = crate::new_token();
            let short_hash = &hash[..8];
            target_file = dest.join(format!("{stem}_{short_hash}.{ext_str}"));
            if target_file.exists() {
                skipped_count += 1;
                continue;
            }
        }

        #[cfg(unix)]
        let link_res = std::os::unix::fs::symlink(file, &target_file);
        #[cfg(windows)]
        let link_res = std::os::windows::fs::symlink_file(file, &target_file);

        if link_res.is_err() {
            if let Err(e) = fs::copy(file, &target_file) {
                eprintln!("{service_label} copy error {}: {e}", file.display());
                failed_count += 1;
                continue;
            }
        }
    }

    let ids = catalog::import(core, &dest, &|done, tot| {
        core.emit("import-progress", json!({"done": done, "total": tot}));
    })?;

    core.emit("catalog-changed", json!({}));
    crate::auto::after_import(core, ids.clone(), "cloud");

    Ok(json!({
        "folder": dest,
        "imported": ids.len(),
        "skipped": skipped_count,
        "failed": failed_count,
        "error": Value::Null,
    }))
}

pub fn apple_detect() -> Value {
    let mut candidates = Vec::new();
    if let Some(pic) = dirs::picture_dir() {
        candidates.push(pic.join("Photos Library.photoslibrary"));
        candidates.push(pic.join("iCloud Photos"));
        candidates.push(pic.join("iCloud Photos/Photos"));
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join("Pictures/Photos Library.photoslibrary"));
        candidates.push(home.join("Library/Mobile Documents/com~apple~CloudDocs/Photos"));
        candidates.push(home.join("Pictures/iCloud Photos"));
    }
    for c in &candidates {
        if c.exists() {
            return json!({ "found": true, "default_path": c.to_string_lossy() });
        }
    }
    let fallback = dirs::picture_dir()
        .map(|p| p.join("Photos Library.photoslibrary"))
        .unwrap_or_default();
    json!({ "found": false, "default_path": fallback.to_string_lossy() })
}

pub fn apple_connect(core: &Core, path: &str) -> Result<Settings, String> {
    let p = Path::new(path.trim());
    if !path.trim().is_empty() && !p.exists() {
        return Err(format!("Path does not exist: {}", path));
    }
    ai::set_key(APPLE_KEY, path.trim())?;
    update_settings(core, |s| s.apple_photos_path = path.trim().into())
}

pub fn apple_import(core: &Arc<Core>) -> Result<Value, String> {
    let path = core.settings.lock().unwrap().apple_photos_path.clone();
    if path.is_empty() {
        return Err("Apple iCloud Photos is not connected".into());
    }
    sync_local_photos_into(core, "Apple iCloud Photos", Path::new(&path), "Apple iCloud Photos")
}

pub fn amazon_detect() -> Value {
    let mut candidates = Vec::new();
    if let Some(pic) = dirs::picture_dir() {
        candidates.push(pic.join("Amazon Photos"));
        candidates.push(pic.join("Amazon Drive/Pictures"));
        candidates.push(pic.join("Amazon Drive"));
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join("Amazon Photos"));
        candidates.push(home.join("Pictures/Amazon Photos"));
        candidates.push(home.join("Amazon Drive/Pictures"));
    }
    for c in &candidates {
        if c.exists() {
            return json!({ "found": true, "default_path": c.to_string_lossy() });
        }
    }
    let fallback = dirs::picture_dir()
        .map(|p| p.join("Amazon Photos"))
        .unwrap_or_default();
    json!({ "found": false, "default_path": fallback.to_string_lossy() })
}

pub fn amazon_connect(core: &Core, path: &str, account: &str) -> Result<Settings, String> {
    let p = Path::new(path.trim());
    if !path.trim().is_empty() && !p.exists() {
        return Err(format!("Path does not exist: {}", path));
    }
    let info = json!({ "path": path.trim(), "account": account.trim() }).to_string();
    ai::set_key(AMAZON_KEY, &info)?;
    update_settings(core, |s| s.amazon_photos_path = path.trim().into())
}

pub fn amazon_import(core: &Arc<Core>) -> Result<Value, String> {
    let path = core.settings.lock().unwrap().amazon_photos_path.clone();
    if path.is_empty() {
        return Err("Amazon Photos is not connected".into());
    }
    sync_local_photos_into(core, "Amazon Photos", Path::new(&path), "Amazon Photos")
}

pub fn adobe_detect() -> Value {
    let mut candidates = Vec::new();
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join("Creative Cloud Files"));
        candidates.push(home.join("Creative Cloud Files (Personal)"));
        candidates.push(home.join("Creative Cloud Files (Team)"));
    }
    for c in &candidates {
        if c.exists() {
            return json!({ "found": true, "default_path": c.to_string_lossy() });
        }
    }
    let fallback = dirs::home_dir()
        .map(|p| p.join("Creative Cloud Files"))
        .unwrap_or_default();
    json!({ "found": false, "default_path": fallback.to_string_lossy() })
}

pub fn adobe_connect(core: &Core, path: &str, account: &str) -> Result<Settings, String> {
    let p = Path::new(path.trim());
    if !path.trim().is_empty() && !p.exists() {
        return Err(format!("Path does not exist: {}", path));
    }
    let info = json!({ "path": path.trim(), "account": account.trim() }).to_string();
    ai::set_key(ADOBE_KEY, &info)?;
    update_settings(core, |s| s.adobe_cloud_path = path.trim().into())
}

pub fn adobe_import(core: &Arc<Core>) -> Result<Value, String> {
    let path = core.settings.lock().unwrap().adobe_cloud_path.clone();
    if path.is_empty() {
        return Err("Adobe Cloud Photos is not connected".into());
    }
    sync_local_photos_into(core, "Adobe Cloud Photos", Path::new(&path), "Adobe Cloud Photos")
}

// ---------------------------------------------------------------------------
// Upload
// ---------------------------------------------------------------------------

/// Upload rendered exports (`files[i]` shows photo `ids[i]`) to `immich`, `google`, `apple`, `amazon`, or `adobe`.
/// Returns the uploaded file names.
pub fn upload(core: &Core, dest: &str, ids: &[i64], files: &[String]) -> Result<Vec<String>, String> {
    let agent = agent();
    let one: Box<dyn Fn(i64, &str) -> Result<String, String> + '_> = match dest {
        "immich" => {
            let (url, key) = immich(core)?;
            Box::new(move |id: i64, file: &str| immich_upload(core, &agent, &url, &key, id, file))
        }
        "google" => {
            let bearer = format!("Bearer {}", google_access_token(core)?);
            Box::new(move |_: i64, file: &str| google_upload(&agent, &bearer, file))
        }
        "apple" => {
            let path = core.settings.lock().unwrap().apple_photos_path.clone();
            let default_dest = core.dir().join("remote").join("Apple iCloud Photos").join("Exports");
            Box::new(move |_: i64, file: &str| copy_to_service_export(Path::new(&path), &default_dest, file))
        }
        "amazon" => {
            let path = core.settings.lock().unwrap().amazon_photos_path.clone();
            let default_dest = core.dir().join("remote").join("Amazon Photos").join("Exports");
            Box::new(move |_: i64, file: &str| copy_to_service_export(Path::new(&path), &default_dest, file))
        }
        "adobe" => {
            let path = core.settings.lock().unwrap().adobe_cloud_path.clone();
            let default_dest = core.dir().join("remote").join("Adobe Cloud Photos").join("Exports");
            Box::new(move |_: i64, file: &str| copy_to_service_export(Path::new(&path), &default_dest, file))
        }
        _ => return Err(format!("unknown upload destination '{dest}'")),
    };
    let (mut done, mut failed) = (vec![], vec![]);
    for (i, (&id, file)) in ids.iter().zip(files).enumerate() {
        match one(id, file) {
            Ok(name) => done.push(name),
            Err(e) => failed.push(format!("{}: {e}", file_name(file))),
        }
        core.emit("export-progress", json!({"label": "Uploading", "done": i + 1, "total": files.len()}));
    }
    if failed.is_empty() {
        return Ok(done);
    }
    Err(format!("uploaded {} of {}; {}", done.len(), files.len(), failed.into_iter().take(3).collect::<Vec<_>>().join("; ")))
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Catalog path, plus the capture time in UTC for Immich's required `fileCreatedAt` (EXIF
/// times are read as this computer's local time), else now. The file's own EXIF date wins.
pub(crate) const UPLOAD_ROW: &str = "SELECT path, COALESCE(strftime('%Y-%m-%dT%H:%M:%SZ', captured_at, 'utc'), \
                          strftime('%Y-%m-%dT%H:%M:%SZ', 'now')) FROM photos WHERE id = ?";

/// Upload one file as a new Immich asset taken at `taken` (UTC, RFC 3339). The reply's `status` is
/// "duplicate" when Immich already has these exact bytes.
pub(crate) fn immich_post(agent: &ureq::Agent, url: &str, key: &str, file: &Path, taken: &str) -> Result<Value, String> {
    let name = file_name(&file.to_string_lossy());
    let device_asset_id = format!("optixel-{}", crate::new_token());
    // deviceAssetId/deviceId are required before Immich 3 and ignored after.
    let fields = [("deviceAssetId", device_asset_id.as_str()), ("deviceId", "optixel-studio"), ("fileCreatedAt", taken), ("fileModifiedAt", taken)];
    let (content_type, body) = multipart(&fields, &name, &fs::read(file).map_err(es)?);
    let reply = agent.post(&format!("{url}/api/assets")).header("x-api-key", key).header("content-type", &content_type).send(&body[..]);
    json_of("Immich", reply) // 201 created, or 200 when Immich already has these exact bytes
}

fn immich_upload(core: &Core, agent: &ureq::Agent, url: &str, key: &str, id: i64, file: &str) -> Result<String, String> {
    let (path, taken): (String, String) = core.db().query_row(UPLOAD_ROW, [id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(es)?;
    let name = file_name(file);
    let v = immich_post(agent, url, key, Path::new(file), &taken)?;
    // Saving an Immich photo back: the edit goes on top of its stack and the original stays.
    if let (Some(orig), Some(new)) = (immich_id(&path), v["id"].as_str()) {
        let asset = json_of("Immich", agent.get(&format!("{url}/api/assets/{orig}")).header("x-api-key", key).call())?;
        let top = asset["stack"]["primaryAssetId"].as_str().unwrap_or(orig);
        if new != top {
            let stack = agent.post(&format!("{url}/api/stacks")).header("x-api-key", key).send_json(json!({"assetIds": [new, top]}));
            json_of("Immich", stack)?;
        }
    }
    Ok(name)
}

/// `multipart/form-data`: text fields, then the file as `assetData`. Export names are
/// already free of quotes and control characters.
fn multipart(fields: &[(&str, &str)], file_name: &str, data: &[u8]) -> (String, Vec<u8>) {
    let b = format!("optixel{}", crate::new_token());
    let mut body = vec![];
    for (k, v) in fields {
        body.extend_from_slice(format!("--{b}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
    }
    body.extend_from_slice(
        format!("--{b}\r\nContent-Disposition: form-data; name=\"assetData\"; filename=\"{file_name}\"\r\nContent-Type: application/octet-stream\r\n\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={b}"), body)
}

/// Library API upload: raw bytes for an upload token, then create the media item.
/// ponytail: one batchCreate per file; send up to 50 per call if API quota ever matters
pub(crate) fn google_upload(agent: &ureq::Agent, bearer: &str, file: &str) -> Result<String, String> {
    let name = file_name(file);
    let mime = match Path::new(&name).extension().and_then(|e| e.to_str()).unwrap_or("") {
        "avif" => "image/avif",
        "png" => "image/png",
        "tif" => "image/tiff",
        _ => "image/jpeg",
    };
    let mut r = agent
        .post("https://photoslibrary.googleapis.com/v1/uploads")
        .header("Authorization", bearer)
        .header("Content-Type", "application/octet-stream")
        .header("X-Goog-Upload-Content-Type", mime)
        .header("X-Goog-Upload-Protocol", "raw")
        .send(fs::File::open(file).map_err(es)?)
        .map_err(es)?;
    let status = r.status().as_u16();
    let token = r.body_mut().read_to_string().map_err(es)?;
    if status >= 400 {
        // Signed in before uploads existed: the token lacks photoslibrary.appendonly.
        let hint = if token.contains("insufficient") { " (disconnect Google Photos and sign in again to allow uploads)" } else { "" };
        return Err(format!("HTTP {status}: {}{hint}", token.chars().take(300).collect::<String>()));
    }
    let v = json_of(
        "Google Photos",
        agent
            .post("https://photoslibrary.googleapis.com/v1/mediaItems:batchCreate")
            .header("Authorization", bearer)
            .send_json(json!({"newMediaItems": [{"simpleMediaItem": {"fileName": name, "uploadToken": token}}]})),
    )?;
    let st = &v["newMediaItemResults"][0]["status"];
    match st["code"].as_i64().unwrap_or(0) {
        0 => Ok(name),
        _ => Err(st["message"].as_str().unwrap_or("Google Photos rejected the file").into()),
    }
}

// ---------------------------------------------------------------------------
// Download + import
// ---------------------------------------------------------------------------

struct Item {
    id: String,
    /// Remote file name (untrusted).
    name: String,
    url: String,
}

/// Remote names are untrusted: keep one plain, portable path component.
pub(crate) fn safe_name(s: &str) -> String {
    let s: String = s.chars().map(|c| if c.is_control() || r#"/\:*?"<>|"#.contains(c) { '_' } else { c }).take(100).collect();
    let s = s.trim().trim_matches('.').trim();
    if s.is_empty() { "untitled".into() } else { s.into() }
}

/// `IMG_0001_<id tail>`: stable across re-imports and unique per remote item.
fn local_stem(it: &Item) -> String {
    let name = safe_name(&it.name);
    let stem = Path::new(&name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let id: String = it.id.chars().filter(char::is_ascii_alphanumeric).collect();
    format!("{stem}_{}", &id[id.len().saturating_sub(8)..])
}

/// Extension to store a download under, None when Optixel can't decode it. The remote
/// name decides, unless the server sends a plain image type for a name we can't read as
/// one (Google may serve a JPEG of a HEIC or RAW original).
fn save_ext(name: &str, content_type: &str) -> Option<String> {
    let named = Path::new(name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let served = match content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "image/jpeg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/webp" => Some("webp"),
        "image/tiff" => Some("tif"),
        _ => None,
    };
    if named == "heic" || named == "heif" {
        return served.map(String::from);
    }
    let raw = develop::RAW_EXTS.contains(&named.as_str()) && matches!(served, None | Some("tif")); // DNG and most RAWs are TIFF containers
    if raw || develop::IMG_EXTS.contains(&named.as_str()) { Some(named) } else { served.map(String::from) }
}

/// Stream one file to `<dir>/<stem>.<ext>`; None when its format is unsupported.
fn download(agent: &ureq::Agent, it: &Item, auth: (&str, &str), dir: &Path, stem: &str) -> Result<Option<PathBuf>, String> {
    let mut r = agent.get(&it.url).header(auth.0, auth.1).call().map_err(es)?;
    let status = r.status().as_u16();
    if status >= 400 {
        return Err(format!("HTTP {status}"));
    }
    let ct = r.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
    let Some(ext) = save_ext(&it.name, ct) else { return Ok(None) };
    // Write aside, then rename: an interrupted download never looks complete.
    static PART_SEQ: AtomicUsize = AtomicUsize::new(0);
    let (path, part) = (
        dir.join(format!("{stem}.{ext}")),
        dir.join(format!("{stem}.{ext}.{}.part", PART_SEQ.fetch_add(1, Ordering::Relaxed))),
    );
    let res = fs::File::create(&part)
        .and_then(|mut f| io::copy(&mut r.body_mut().as_reader(), &mut f))
        .and_then(|_| fs::rename(&part, &path));
    if let Err(e) = res {
        let _ = fs::remove_file(&part);
        return Err(es(e));
    }
    Ok(Some(path))
}

/// Download what `remote/<folder…>` doesn't have yet, then import that folder.
fn fetch_and_import(core: &Arc<Core>, folder: &[&str], skipped: usize, items: Vec<Item>, auth: (&str, &str)) -> Result<Value, String> {
    let dir = folder.iter().fold(core.dir().join("remote"), |d, f| d.join(safe_name(f)));
    fs::create_dir_all(&dir).map_err(es)?;
    let have: HashSet<String> = fs::read_dir(&dir)
        .map_err(es)?
        .flatten()
        .filter_map(|e| e.path().file_stem().map(|s| s.to_string_lossy().into_owned()))
        .collect();
    let todo: Vec<(String, Item)> =
        items.into_iter().map(|it| (local_stem(&it), it)).filter(|(stem, _)| !have.contains(stem)).collect();
    let (agent, done) = (agent(), AtomicUsize::new(0));
    let results: Vec<Result<Option<PathBuf>, String>> = todo
        .par_iter()
        .map(|(stem, it)| {
            let r = download(&agent, it, auth, &dir, stem).map_err(|e| format!("{}: {e}", it.name));
            let n = done.fetch_add(1, Ordering::Relaxed) + 1;
            core.emit("import-progress", json!({"label": "Downloading", "done": n, "total": todo.len()}));
            r
        })
        .collect();
    let failed: Vec<&String> = results.iter().filter_map(|r| r.as_ref().err()).collect();
    for e in &failed {
        eprintln!("remote download {e}");
    }
    let ids = catalog::import(core, &dir, &|done, total| core.emit("import-progress", json!({"done": done, "total": total})))?;
    let imported = ids.len();
    core.emit("catalog-changed", json!({}));
    crate::auto::after_import(core, ids, "cloud");
    Ok(json!({
        "folder": dir,
        "imported": imported,
        "skipped": skipped + results.iter().filter(|r| matches!(r, Ok(None))).count(),
        "failed": failed.len(),
        "error": failed.first(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_names_stay_inside_the_folder() {
        assert_eq!(safe_name("../../.zshrc"), "_.._.zshrc");
        assert_eq!(safe_name(".."), "untitled");
        assert_eq!(safe_name("a\\b:c/IMG_1.JPG"), "a_b_c_IMG_1.JPG");
        assert_eq!(safe_name("  Trip. "), "Trip");
        let it = Item { id: "0198c1d2-7e4f-7a3b-9c5d-1e2f3a4b5c6d".into(), name: "../IMG_0001.CR3".into(), url: String::new() };
        assert_eq!(local_stem(&it), "_IMG_0001_3a4b5c6d");
    }

    #[test]
    fn saved_extension_follows_the_bytes() {
        assert_eq!(save_ext("IMG_1.JPG", "").as_deref(), Some("jpg"));
        assert_eq!(save_ext("IMG_1.CR3", "application/octet-stream").as_deref(), Some("cr3"));
        assert_eq!(save_ext("IMG_1.DNG", "image/tiff").as_deref(), Some("dng"));
        assert_eq!(save_ext("IMG_1.DNG", "image/jpeg").as_deref(), Some("jpg"));
        assert_eq!(save_ext("IMG_1.HEIC", "image/jpeg; charset=binary").as_deref(), Some("jpg"));
        assert_eq!(save_ext("IMG_1.HEIC", "image/heic"), None);
        assert_eq!(save_ext("clip.mp4", "video/mp4"), None);
    }

    #[test]
    fn format_http_error_extracts_immich_json_message() {
        let json_body = r#"{"message":"Missing required permission: stack.create","error":"Forbidden","statusCode":403}"#;
        assert_eq!(
            format_http_error("Immich", 403, json_body),
            "Immich returned HTTP 403: Missing required permission: stack.create"
        );
        let arr_body = r#"{"message":["first","second"],"error":"Bad Request","statusCode":400}"#;
        assert_eq!(
            format_http_error("Immich", 400, arr_body),
            "Immich returned HTTP 400: first; second"
        );
        assert_eq!(
            format_http_error("Immich", 502, "  bad gateway  "),
            "Immich returned HTTP 502: bad gateway"
        );
    }

    #[test]
    fn immich_addresses_normalise() {
        assert_eq!(immich_base("192.168.1.5:2283/api/"), "http://192.168.1.5:2283");
        assert_eq!(immich_base(" https://photos.example.net/ "), "https://photos.example.net");
    }

    /// Fake Immich on loopback: browse a two-page album in place, open a JPEG original and a
    /// HEIC (through its full-size rendition) on demand, then save an edit back as a stack.
    #[test]
    fn immich_album_opens_in_place_and_saves_back() {
        let mut jpeg = vec![];
        image::DynamicImage::new_rgb8(8, 8).write_to(&mut io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let originals = std::sync::Arc::new(AtomicUsize::new(0));
        let hits = originals.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                assert!(req.headers().iter().any(|h| h.field.equiv("x-api-key") && h.value.as_str() == "k"));
                let mut bytes = vec![];
                req.as_reader().read_to_end(&mut bytes).unwrap();
                let body = String::from_utf8_lossy(&bytes);
                let json = |v: Value| ("application/json", v.to_string().into_bytes());
                let put = *req.method() == tiny_http::Method::Put;
                let (ct, data) = match req.url() {
                    "/api/albums" => json(json!([{"id": "a1", "albumName": "Trip", "assetCount": 2}])),
                    "/api/search/metadata" => {
                        let q = serde_json::from_str::<Value>(&body).unwrap();
                        assert_eq!((q["order"].as_str(), q["size"].as_u64()), (Some("asc"), Some(250)));
                        let first = q["page"] == 1;
                        let items = if first {
                            json!([{"id": "u-1", "originalFileName": "IMG_1.JPG", "localDateTime": "2024-05-01T12:34:56.000Z", "isFavorite": true,
                                    "exifInfo": {"make": "FUJIFILM", "model": "X-T5", "iso": 200, "rating": 4}}])
                        } else {
                            json!([{"id": "u-2", "originalFileName": "IMG_2.HEIC"}])
                        };
                        json(json!({"assets": {"items": items, "nextPage": if first { json!("2") } else { Value::Null }}}))
                    }
                    "/api/assets/u-1/thumbnail" | "/api/assets/u-2/thumbnail" | "/api/assets/u-2/thumbnail?size=fullsize" => ("image/jpeg", jpeg.clone()),
                    "/api/assets/u-1/original" => {
                        hits.fetch_add(1, Ordering::SeqCst);
                        ("image/jpeg", jpeg.clone())
                    }
                    "/api/assets" if put => {
                        let v = serde_json::from_str::<Value>(&body).unwrap();
                        assert_eq!(v, json!({"ids": ["u-1"], "rating": -1, "isFavorite": false}));
                        ("", vec![]) // 204 No Content, as Immich replies
                    }
                    "/api/assets" => {
                        // EXIF local time → UTC: the day can shift with this machine's time zone.
                        assert!(body.contains("name=\"fileCreatedAt\"\r\n\r\n2024-0"), "{body}");
                        json(json!({"id": "n1", "status": "created"}))
                    }
                    "/api/assets/u-1" => json(json!({"id": "u-1", "stack": null})),
                    "/api/stacks" => {
                        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["assetIds"], json!(["n1", "u-1"]));
                        json(json!({"id": "s1"}))
                    }
                    _ => ("text/plain", vec![]),
                };
                let code = if ct.is_empty() { 204 } else if data.is_empty() { 500 } else { 200 };
                let h = tiny_http::Header::from_bytes(&b"Content-Type"[..], ct.as_bytes()).unwrap();
                let _ = req.respond(tiny_http::Response::from_data(data).with_status_code(code).with_header(h));
            }
        });
        let dir = std::env::temp_dir().join(format!("ols-remote-test-{}", crate::new_token()));
        let core = Core::open(dir.clone()).unwrap();
        let page = |n| open_from_immich(&core, &url, "k", Some("a1"), n, "asc").unwrap()["next"].as_u64();
        let album = || catalog::query(&core.db(), &catalog::Filter { immich_album: Some("a1".into()), ..Default::default() }).unwrap();
        assert_eq!((page(1), album().len()), (Some(2), 1), "one page at a time");
        assert_eq!((page(2), album().len()), (None, 2));
        assert!(album().iter().all(|p| core.thumb_path(p.id).exists()));
        let p = album().into_iter().find(|p| p.path == "immich://u-1").unwrap();
        assert_eq!((p.camera.as_deref(), p.captured_at.as_deref()), (Some("FUJIFILM X-T5"), Some("2024-05-01 12:34:56")));
        assert_eq!((p.rating, p.flag), (4, 1), "Immich stars and favorite arrive as rating and pick");
        assert_eq!((page(1), album().len()), (Some(2), 1), "reopening starts the album over");
        let creds = || Ok((url.clone(), "k".to_string()));
        let reject = catalog::Culling { rating: Some(2), flag: Some("reject".into()), ..Default::default() };
        catalog::update(&core.db(), &[p.id], &reject).unwrap();
        push_to_immich(&core, &[p.id], creds).unwrap();
        assert_eq!(originals.load(Ordering::SeqCst), 0, "browsing must not download originals");
        let file = original_from_immich(&core, "u-1", creds).unwrap();
        assert_eq!(original_from_immich(&core, "u-1", creds).unwrap(), file);
        assert_eq!(originals.load(Ordering::SeqCst), 1, "an opened original is downloaded once");
        assert!(original_from_immich(&core, "u-2", creds).unwrap().ends_with("IMG_2_u2.jpg"));
        assert_eq!(immich_upload(&core, &agent(), &url, "k", p.id, &file.display().to_string()), Ok("IMG_1_u1.jpg".to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn immich_all_photos_opens_without_album_or_favorite_filter() {
        let mut jpeg = vec![];
        image::DynamicImage::new_rgb8(8, 8).write_to(&mut io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut bytes = vec![];
                req.as_reader().read_to_end(&mut bytes).unwrap();
                let body = String::from_utf8_lossy(&bytes);
                let json = |v: Value| ("application/json", v.to_string().into_bytes());
                let (ct, data) = match req.url() {
                    "/api/search/metadata" => {
                        let q = serde_json::from_str::<Value>(&body).unwrap();
                        assert_eq!(q["order"].as_str(), Some("desc"), "expected desc order in search query: {q}");
                        assert!(q.get("albumIds").is_none(), "expected no albumIds filter for All Photos: {q}");
                        assert!(q.get("isFavorite").is_none(), "expected no isFavorite filter for All Photos: {q}");
                        json(json!({"assets": {"items": [
                            {"id": "u-fav", "originalFileName": "IMG_FAV.JPG", "isFavorite": true},
                            {"id": "u-reg", "originalFileName": "IMG_REG.JPG", "isFavorite": false}
                        ], "nextPage": Value::Null}}))
                    }
                    "/api/assets/u-fav/thumbnail" | "/api/assets/u-reg/thumbnail" => ("image/jpeg", jpeg.clone()),
                    _ => ("text/plain", vec![]),
                };
                let code = if data.is_empty() { 500 } else { 200 };
                let h = tiny_http::Header::from_bytes(&b"Content-Type"[..], ct.as_bytes()).unwrap();
                let _ = req.respond(tiny_http::Response::from_data(data).with_status_code(code).with_header(h));
            }
        });
        let dir = std::env::temp_dir().join(format!("ols-remote-all-test-{}", crate::new_token()));
        let core = Core::open(dir.clone()).unwrap();
        let res = open_from_immich(&core, &url, "k", Some("all"), 1, "desc").unwrap();
        assert_eq!(res["next"], Value::Null);
        let photos = catalog::query(&core.db(), &catalog::Filter { immich_album: Some("all".into()), ..Default::default() }).unwrap();
        let paths: Vec<&str> = photos.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&"immich://u-fav"));
        assert!(paths.contains(&"immich://u-reg"));
        assert!(photos.iter().all(|p| p.thumb_v >= 1 && fs::metadata(core.thumb_path(p.id)).is_ok_and(|m| m.len() > 0)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn immich_thumbnail_fallback_and_version_bump() {
        let mut jpeg = vec![];
        image::DynamicImage::new_rgb8(800, 800).write_to(&mut io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut bytes = vec![];
                req.as_reader().read_to_end(&mut bytes).unwrap();
                let json = |v: Value| (200, "application/json", v.to_string().into_bytes());
                let (code, ct, data) = match req.url() {
                    "/api/search/metadata" => json(json!({"assets": {"items": [
                        {"id": "u-miss", "originalFileName": "IMG_MISS.JPG"}
                    ], "nextPage": Value::Null}})),
                    "/api/assets/u-miss/thumbnail" => (404, "text/plain", b"not found".to_vec()),
                    "/api/assets/u-miss/thumbnail?size=preview" => (200, "image/jpeg", jpeg.clone()),
                    _ => (500, "text/plain", vec![]),
                };
                let h = tiny_http::Header::from_bytes(&b"Content-Type"[..], ct.as_bytes()).unwrap();
                let _ = req.respond(tiny_http::Response::from_data(data).with_status_code(code).with_header(h));
            }
        });
        let dir = std::env::temp_dir().join(format!("ols-remote-thumb-test-{}", crate::new_token()));
        let core = Core::open(dir.clone()).unwrap();
        open_from_immich(&core, &url, "k", Some("a1"), 1, "asc").unwrap();
        let photos = catalog::query(&core.db(), &catalog::Filter { immich_album: Some("a1".into()), ..Default::default() }).unwrap();
        assert_eq!(photos.len(), 1);
        assert!(photos[0].thumb_v >= 1, "thumb_v should bump after thumbnail write");
        let tp = core.thumb_path(photos[0].id);
        assert!(fs::metadata(&tp).is_ok_and(|m| m.len() > 0));
        let thumb_img = image::open(&tp).unwrap();
        assert!(thumb_img.width() <= 600 && thumb_img.height() <= 600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn immich_concurrent_original_downloads_once() {
        let mut jpeg = vec![];
        image::DynamicImage::new_rgb8(8, 8).write_to(&mut io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        std::thread::spawn(move || {
            for req in server.incoming_requests() {
                let (code, ct, data) = match req.url() {
                    "/api/assets/u-conc/original" => {
                        hits_srv.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(50));
                        (200, "image/jpeg", jpeg.clone())
                    }
                    _ => (404, "text/plain", vec![]),
                };
                let h = tiny_http::Header::from_bytes(&b"Content-Type"[..], ct.as_bytes()).unwrap();
                let _ = req.respond(tiny_http::Response::from_data(data).with_status_code(code).with_header(h));
            }
        });
        let dir = std::env::temp_dir().join(format!("ols-remote-conc-test-{}", crate::new_token()));
        let core = Arc::new(Core::open(dir.clone()).unwrap());
        catalog::add_photo(&core.db(), "immich://u-conc", "Immich", "IMG_CONC.JPG", &Default::default(), &Default::default()).unwrap();
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let core = core.clone();
                let url = url.clone();
                std::thread::spawn(move || original_from_immich(&core, "u-conc", || Ok((url, "k".to_string()))))
            })
            .collect();
        let paths: Vec<PathBuf> = handles.into_iter().map(|h| h.join().unwrap().unwrap()).collect();
        assert!(paths.iter().all(|p| p == &paths[0] && p.is_file()));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "concurrent opens must download the original only once");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_asset_ids_and_urls_reject_traversal_or_plaintext() {
        assert!(is_safe_asset_id("u-1"));
        assert!(is_safe_asset_id("0198c1d2-7e4f-7a3b-9c5d-1e2f3a4b5c6d"));
        assert!(!is_safe_asset_id(".."));
        assert!(!is_safe_asset_id("../admin"));
        assert!(!is_safe_asset_id("a/b"));
        assert!(!is_safe_asset_id("a?token=1"));
        assert!(!is_safe_asset_id("a#frag"));
        assert!(!is_safe_asset_id(""));

        assert!(is_https_url("https://lh3.googleusercontent.com/abc"));
        assert!(!is_https_url("http://lh3.googleusercontent.com/abc"));
        assert!(!is_https_url("file:///etc/passwd"));
    }

    #[test]
    fn immich_rejects_invalid_stored_url() {
        let dir = std::env::temp_dir().join(format!("ols-remote-url-test-{}", crate::new_token()));
        let core = Core::open(dir.clone()).unwrap();
        core.settings.lock().unwrap().immich_url = "file:///etc/passwd".into();
        let err = immich(&core).unwrap_err();
        assert!(err.contains("http or https"), "unexpected error: {err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn google_webview_url_policy_allows_https_and_blocks_local_schemes() {
        let ok_urls = [
            "https://photos.google.com/",
            "https://accounts.google.com/v3/signin",
            "about:blank",
            "blob:https://photos.google.com/12345",
        ];
        for u in ok_urls {
            let parsed = tauri::Url::parse(u).unwrap();
            assert!(is_allowed_google_webview_url(&parsed), "expected allowed URL: {u}");
        }
        let blocked_urls = [
            "http://photos.google.com/",
            "file:///etc/passwd",
            "tauri://localhost",
            "asset://localhost/thumb.jpg",
            "ipc://localhost/cmd",
            "javascript:alert(1)",
            "data:text/html,<h1>hi</h1>",
        ];
        for u in blocked_urls {
            let parsed = tauri::Url::parse(u).unwrap();
            assert!(!is_allowed_google_webview_url(&parsed), "expected blocked URL: {u}");
        }
    }

    #[test]
    fn google_webview_ingest_single_image_and_dedup() {
        let dir = std::env::temp_dir().join(format!("ols-gwebview-single-{}", crate::new_token()));
        let core = Arc::new(Core::open(dir.clone()).unwrap());
        let staging = core.dir().join("remote").join("Google Photos").join(".webview-staging");
        fs::create_dir_all(&staging).unwrap();

        let mut jpeg = vec![];
        image::DynamicImage::new_rgb8(8, 8)
            .write_to(&mut io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .unwrap();

        let first = staging.join("IMG_1001.JPG");
        fs::write(&first, &jpeg).unwrap();
        let r1 = ingest_google_webview_download(&core, &first, None, false).unwrap();
        assert_eq!(r1["imported"].as_u64(), Some(1));
        assert_eq!(r1["extracted"].as_u64(), Some(1));
        assert_eq!(r1["skipped"].as_u64(), Some(0));
        assert_eq!(r1["open_in_develop"].as_bool(), Some(false));
        let first_id = r1["ids"].as_array().and_then(|a| a.first()).and_then(|v| v.as_i64());
        assert!(first_id.is_some(), "expected catalog id for newly imported photo");
        assert!(!first.exists(), "staged file should be moved out");

        let second = staging.join("IMG_1001.JPG");
        fs::write(&second, &jpeg).unwrap();
        let r2 = ingest_google_webview_download(&core, &second, None, true).unwrap();
        assert_eq!(r2["imported"].as_u64(), Some(0));
        assert_eq!(r2["extracted"].as_u64(), Some(0));
        assert_eq!(r2["open_in_develop"].as_bool(), Some(true));
        assert_eq!(
            r2["ids"].as_array().and_then(|a| a.first()).and_then(|v| v.as_i64()),
            first_id,
            "deduplicated re-download must still resolve existing catalog id for Develop"
        );
        assert!(!second.exists(), "duplicate staged file should be removed");

        let dest = core.dir().join("remote").join("Google Photos");
        let files: Vec<_> = fs::read_dir(&dest)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file())
            .collect();
        assert_eq!(files.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn google_webview_ingest_zip_extracts_images_and_blocks_traversal() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("ols-gwebview-zip-{}", crate::new_token()));
        let core = Arc::new(Core::open(dir.clone()).unwrap());
        let staging = core.dir().join("remote").join("Google Photos").join(".webview-staging");
        fs::create_dir_all(&staging).unwrap();

        let mut jpeg = vec![];
        image::DynamicImage::new_rgb8(8, 8)
            .write_to(&mut io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .unwrap();

        let zip_path = staging.join("Photos-001.zip");
        {
            let f = fs::File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("../../escaped.jpg", opts).unwrap();
            zw.write_all(&jpeg).unwrap();
            zw.start_file("Album/IMG_2002.jpg", opts).unwrap();
            zw.write_all(&jpeg).unwrap();
            zw.start_file("Album/IMG_2002.jpg.supplemental-metadata.json", opts).unwrap();
            zw.write_all(br#"{"title":"IMG_2002"}"#).unwrap();
            zw.start_file("__MACOSX/Album/._IMG_2002.jpg", opts).unwrap();
            zw.write_all(b"junk").unwrap();
            zw.finish().unwrap();
        }

        let res = ingest_google_webview_download(&core, &zip_path, None, false).unwrap();
        assert_eq!(res["imported"].as_u64(), Some(2));
        assert_eq!(res["extracted"].as_u64(), Some(2));
        assert_eq!(res["skipped"].as_u64(), Some(1));
        assert_eq!(res["ids"].as_array().map(|a| a.len()), Some(2));
        assert!(!zip_path.exists(), "temporary zip archive should be removed");
        assert!(!core.dir().join("escaped.jpg").exists(), "path traversal must be blocked");

        let dest = core.dir().join("remote").join("Google Photos");
        assert!(dest.join("escaped.jpg").is_file());
        assert!(dest.join("IMG_2002.jpg").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn google_webview_context_parses_sections_and_albums() {
        assert_eq!(
            parse_google_webview_context("https://photos.google.com/", "Photos - Google Photos"),
            ("photos".into(), None)
        );
        assert_eq!(
            parse_google_webview_context("https://photos.google.com/u/1/favorites", "Favorites - Google Photos"),
            ("favorites".into(), None)
        );
        assert_eq!(
            parse_google_webview_context("https://photos.google.com/albums", "Albums - Google Photos"),
            ("albums".into(), None)
        );
        assert_eq!(
            parse_google_webview_context("https://photos.google.com/search/_tra_", "Recently added - Google Photos"),
            ("recent".into(), None)
        );
        assert_eq!(
            parse_google_webview_context("https://photos.google.com/search/tokyo", "tokyo - Google Photos"),
            ("search".into(), None)
        );
        assert_eq!(
            parse_google_webview_context("https://photos.google.com/u/0/album/AF1QipN123", "Japan Trip 2025 - Google Photos"),
            ("album".into(), Some("Japan Trip 2025".into()))
        );
        assert_eq!(
            parse_google_webview_context("https://photos.google.com/album/AF1QipN123", "Google Photos"),
            ("album".into(), None)
        );
    }

    #[test]
    fn google_webview_url_builder_encodes_search_queries() {
        assert_eq!(
            build_google_webview_url("photos", None).unwrap().as_str(),
            "https://photos.google.com/"
        );
        assert_eq!(
            build_google_webview_url("favorites", None).unwrap().as_str(),
            "https://photos.google.com/favorites"
        );
        assert_eq!(
            build_google_webview_url("albums", None).unwrap().as_str(),
            "https://photos.google.com/albums"
        );
        assert_eq!(
            build_google_webview_url("recent", None).unwrap().as_str(),
            "https://photos.google.com/search/_tra_"
        );
        assert_eq!(
            build_google_webview_url("search", Some("tokyo trip & food")).unwrap().as_str(),
            "https://photos.google.com/search/tokyo%20trip%20%26%20food"
        );
        assert!(build_google_webview_url("invalid", None).is_err());
    }

    #[test]
    fn google_webview_ingest_into_album_subfolder() {
        let dir = std::env::temp_dir().join(format!("ols-gwebview-album-{}", crate::new_token()));
        let core = Arc::new(Core::open(dir.clone()).unwrap());
        let staging = core.dir().join("remote").join("Google Photos").join(".webview-staging");
        fs::create_dir_all(&staging).unwrap();

        let mut jpeg = vec![];
        image::DynamicImage::new_rgb8(8, 8)
            .write_to(&mut io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .unwrap();

        let staged = staging.join("IMG_3001.jpg");
        fs::write(&staged, &jpeg).unwrap();
        let res = ingest_google_webview_download(&core, &staged, Some("Japan/Trip: 2025"), true).unwrap();
        assert_eq!(res["imported"].as_u64(), Some(1));
        assert_eq!(res["album"].as_str(), Some("Japan_Trip_ 2025"));
        assert_eq!(res["open_in_develop"].as_bool(), Some(true));
        assert_eq!(res["ids"].as_array().map(|a| a.len()), Some(1));

        let dest = core.dir().join("remote").join("Google Photos").join("Japan_Trip_ 2025");
        assert!(dest.join("IMG_3001.jpg").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn google_webview_download_url_classifier() {
        assert!(is_google_download_url(&tauri::Url::parse("https://lh3.googleusercontent.com/abc=d").unwrap()));
        assert!(is_google_download_url(&tauri::Url::parse("https://video-downloads.googleusercontent.com/xyz").unwrap()));
        assert!(is_google_download_url(&tauri::Url::parse("https://photos.google.com/share/download/123").unwrap()));
        assert!(!is_google_download_url(&tauri::Url::parse("https://photos.google.com/albums").unwrap()));
        assert!(!is_google_download_url(&tauri::Url::parse("https://accounts.google.com/v3/signin").unwrap()));
        assert!(!is_google_download_url(&tauri::Url::parse("http://lh3.googleusercontent.com/abc=d").unwrap()));
    }

    #[test]
    fn google_webview_url_allowlist_blocks_untrusted_origins() {
        assert!(is_allowed_google_webview_url(&tauri::Url::parse("about:blank").unwrap()));
        assert!(is_allowed_google_webview_url(&tauri::Url::parse("https://photos.google.com/").unwrap()));
        assert!(is_allowed_google_webview_url(&tauri::Url::parse("https://accounts.google.com/v3/signin").unwrap()));
        assert!(is_allowed_google_webview_url(&tauri::Url::parse("https://lh3.googleusercontent.com/abc").unwrap()));
        assert!(is_allowed_google_webview_url(&tauri::Url::parse("blob:https://photos.google.com/1234-5678").unwrap()));
        assert!(!is_allowed_google_webview_url(&tauri::Url::parse("https://evil.example.com/").unwrap()));
        assert!(!is_allowed_google_webview_url(&tauri::Url::parse("blob:https://evil.example.com/1234").unwrap()));
        assert!(!is_allowed_google_webview_url(&tauri::Url::parse("javascript:alert(1)").unwrap()));
        assert!(!is_allowed_google_webview_url(&tauri::Url::parse("file:///etc/passwd").unwrap()));
    }
}
