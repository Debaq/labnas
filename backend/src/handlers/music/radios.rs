//! Radios por internet. El directorio es Radio Browser (radio-browser.info: abierto,
//! sin clave, ~50 mil estaciones, ~500 de Chile); a ese servicio solo le llegan los
//! terminos de busqueda. Una radio suena por el mismo reproductor (mpv) como una pista
//! con id `radio:<uuid>` y duracion 0 (en vivo), asi que cola, historial y listas sirven
//! igual. Toda estacion que suena queda en `music_stations`: el reproductor saca la URL
//! de ahi (el cliente nunca la manda) y las favoritas del laboratorio funcionan aunque
//! el directorio no responda.

use super::*;
use axum::Extension;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex as StdMutex};
use std::time::{Duration, Instant};

use crate::db::db_op;
use crate::error::ApiError;
use crate::roles::Level;
use crate::state::SessionInfo;
use crate::textutil::take_chars;

pub const RADIO_PREFIX: &str = "radio:";
const CUSTOM_PREFIX: &str = "custom-";
const DIRECTORY_HOSTS: &[&str] = &["de1.api.radio-browser.info", "all.api.radio-browser.info"];
const SEARCH_LIMIT: u32 = 60;
const SEARCH_TTL: Duration = Duration::from_secs(10 * 60);
const COUNTRIES_TTL: Duration = Duration::from_secs(24 * 3600);

pub fn is_radio_id(id: &str) -> bool {
    id.starts_with(RADIO_PREFIX)
}

fn bad(msg: impl Into<String>) -> ApiError {
    (StatusCode::BAD_REQUEST, msg.into())
}

fn now_str() -> String {
    chrono::Local::now().naive_local().format("%Y-%m-%dT%H:%M:%S").to_string()
}

fn publish(state: &AppState) {
    state.events.publish("music.radios", (), crate::events::Audience::All, Some("music"));
}

// --- Tipos ---

#[derive(Debug, Clone, Serialize, Default)]
pub struct Station {
    pub uuid: String,
    pub name: String,
    pub url: String,
    pub favicon: String,
    pub homepage: String,
    pub country: String,
    pub countrycode: String,
    pub state: String,
    pub tags: String,
    pub codec: String,
    pub bitrate: u32,
    pub custom: bool,
    pub favorite: bool,
    pub favorited_by: Option<String>,
}

/// Estacion tal como la entrega Radio Browser (casi todo puede venir null)
#[derive(Debug, Deserialize)]
struct RbStation {
    #[serde(default)]
    stationuuid: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    url_resolved: Option<String>,
    #[serde(default)]
    favicon: Option<String>,
    #[serde(default)]
    homepage: Option<String>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    countrycode: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    tags: Option<String>,
    #[serde(default)]
    codec: Option<String>,
    #[serde(default)]
    bitrate: Option<i64>,
}

/// Limpia un texto del directorio: sin espacios de mas, sin caracteres de control
fn clean(s: Option<String>, max: usize) -> String {
    let s = s.unwrap_or_default();
    let joined = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = joined.trim_matches(|c: char| c == '|' || c == '-' || c.is_whitespace());
    take_chars(trimmed, max)
}

/// Solo http(s) para el logo; si no, se omite
fn clean_link(s: Option<String>) -> String {
    let s = clean(s, 500);
    if s.starts_with("https://") || s.starts_with("http://") { s } else { String::new() }
}

impl RbStation {
    fn into_station(self) -> Option<Station> {
        if !valid_uuid(&self.stationuuid) || self.stationuuid.starts_with(CUSTOM_PREFIX) {
            return None;
        }
        let url = clean(self.url_resolved.filter(|u| !u.trim().is_empty()).or(self.url), 1000);
        let name = clean(self.name, 120);
        if url.is_empty() || name.is_empty() {
            return None;
        }
        Some(Station {
            uuid: self.stationuuid,
            name,
            url,
            favicon: clean_link(self.favicon),
            homepage: clean_link(self.homepage),
            country: clean(self.country, 80),
            countrycode: clean(self.countrycode, 2).to_ascii_uppercase(),
            state: clean(self.state, 80),
            tags: clean(self.tags, 200),
            codec: clean(self.codec, 20),
            bitrate: self.bitrate.unwrap_or(0).clamp(0, 100_000) as u32,
            ..Default::default()
        })
    }
}

fn valid_uuid(uuid: &str) -> bool {
    !uuid.is_empty() && uuid.len() <= 64 && uuid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Linea secundaria de la pista: ciudad, pais o generos
fn station_subtitle(s: &Station) -> String {
    let place = match (s.state.is_empty(), s.country.is_empty()) {
        (false, false) => format!("{}, {}", s.state, s.country),
        (true, false) => s.country.clone(),
        (false, true) => s.state.clone(),
        (true, true) => String::new(),
    };
    if place.is_empty() {
        let tags: Vec<&str> = s.tags.split(',').map(str::trim).filter(|t| !t.is_empty()).take(3).collect();
        if tags.is_empty() { "Radio en vivo".to_string() } else { format!("Radio · {}", tags.join(", ")) }
    } else {
        format!("Radio · {place}")
    }
}

pub(super) fn station_track(s: &Station) -> MusicTrack {
    MusicTrack {
        id: format!("{RADIO_PREFIX}{}", s.uuid),
        title: s.name.clone(),
        artist: station_subtitle(s),
        thumbnail: s.favicon.clone(),
        duration: 0,
        added_by: None,
    }
}

// --- Base de datos ---

const SELECT: &str = "SELECT uuid, name, url, favicon, homepage, country, countrycode, state, tags, codec, \
                      bitrate, custom, favorite, favorited_by FROM music_stations";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Station> {
    Ok(Station {
        uuid: r.get(0)?,
        name: r.get(1)?,
        url: r.get(2)?,
        favicon: r.get(3)?,
        homepage: r.get(4)?,
        country: r.get(5)?,
        countrycode: r.get(6)?,
        state: r.get(7)?,
        tags: r.get(8)?,
        codec: r.get(9)?,
        bitrate: r.get::<_, i64>(10)?.max(0) as u32,
        custom: r.get(11)?,
        favorite: r.get(12)?,
        favorited_by: r.get(13)?,
    })
}

fn load_station(conn: &Connection, uuid: &str) -> Result<Option<Station>, String> {
    conn.query_row(&format!("{SELECT} WHERE uuid = ?1"), params![uuid], row)
        .optional()
        .map_err(|e| e.to_string())
}

/// Guarda o actualiza los datos del directorio (no toca favorita ni contadores)
fn upsert_station(conn: &Connection, s: &Station) -> Result<(), String> {
    conn.execute(
        "INSERT INTO music_stations (uuid, name, url, favicon, homepage, country, countrycode, state, tags, codec, bitrate, custom)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(uuid) DO UPDATE SET name = excluded.name, url = excluded.url, favicon = excluded.favicon,
            homepage = excluded.homepage, country = excluded.country, countrycode = excluded.countrycode,
            state = excluded.state, tags = excluded.tags, codec = excluded.codec, bitrate = excluded.bitrate",
        params![s.uuid, s.name, s.url, s.favicon, s.homepage, s.country, s.countrycode, s.state, s.tags,
                s.codec, s.bitrate, s.custom],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn favorite_uuids(conn: &Connection) -> Result<HashMap<String, Option<String>>, String> {
    let mut stmt = conn
        .prepare("SELECT uuid, favorited_by FROM music_stations WHERE favorite = 1")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
}

// --- Directorio (Radio Browser) ---

static CACHE: LazyLock<StdMutex<HashMap<String, (Instant, serde_json::Value)>>> =
    LazyLock::new(Default::default);

/// GET al directorio con cache en memoria; prueba los servidores en orden
async fn directory_get(path_and_query: &str, ttl: Duration) -> Result<serde_json::Value, ApiError> {
    if let Some((at, v)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(path_and_query) {
        if at.elapsed() < ttl {
            return Ok(v.clone());
        }
    }
    let mut last_err = String::new();
    for host in DIRECTORY_HOSTS {
        let url = format!("https://{host}{path_and_query}");
        let res = crate::netguard::public_client()
            .get(&url)
            .header(reqwest::header::USER_AGENT, concat!("LabNAS/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(10))
            .send()
            .await;
        match res {
            Ok(r) if r.status().is_success() => match r.json::<serde_json::Value>().await {
                Ok(v) => {
                    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
                    if cache.len() > 300 {
                        cache.retain(|_, (at, _)| at.elapsed() < SEARCH_TTL);
                    }
                    cache.insert(path_and_query.to_string(), (Instant::now(), v.clone()));
                    return Ok(v);
                }
                Err(e) => last_err = e.to_string(),
            },
            Ok(r) => last_err = format!("HTTP {}", r.status()),
            Err(e) => last_err = e.to_string(),
        }
    }
    eprintln!("[radios] radio-browser no responde: {last_err}");
    Err((StatusCode::BAD_GATEWAY, "El directorio de radios no responde, intenta en un rato".to_string()))
}

fn parse_stations(v: serde_json::Value) -> Vec<Station> {
    serde_json::from_value::<Vec<RbStation>>(v)
        .unwrap_or_default()
        .into_iter()
        .filter_map(RbStation::into_station)
        .collect()
}

async fn directory_station(uuid: &str) -> Result<Option<Station>, ApiError> {
    let v = directory_get(&format!("/json/stations/byuuid?uuids={uuid}"), SEARCH_TTL).await?;
    Ok(parse_stations(v).into_iter().find(|s| s.uuid == uuid))
}

/// Estacion para reproducir o marcar: refresca los datos del directorio si responde
/// (las URL cambian) y si no usa lo guardado.
async fn ensure_station(state: &AppState, uuid: &str) -> Result<Station, ApiError> {
    if !valid_uuid(uuid) {
        return Err(bad("Radio no valida"));
    }
    let id = uuid.to_string();
    let saved = db_op(&state.db, move |c| load_station(c, &id)).await?;
    if uuid.starts_with(CUSTOM_PREFIX) {
        return saved.ok_or((StatusCode::NOT_FOUND, "Radio no encontrada".to_string()));
    }
    match directory_station(uuid).await {
        Ok(Some(fresh)) => {
            let f = fresh.clone();
            db_op(&state.db, move |c| upsert_station(c, &f)).await?;
            let id = uuid.to_string();
            Ok(db_op(&state.db, move |c| load_station(c, &id)).await?.unwrap_or(fresh))
        }
        Ok(None) => saved.ok_or((StatusCode::NOT_FOUND, "Radio no encontrada".to_string())),
        Err(e) => saved.ok_or(e),
    }
}

/// La URL del stream solo puede apuntar a internet: nada de localhost, LAN ni Tailscale
/// (mpv corre en el NAS). Se resuelve el nombre y se revisan todas sus IPs.
pub(super) async fn validate_stream_url(raw: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| "URL no valida".to_string())?;
    crate::netguard::check_url(&url)?;
    let host = url.host_str().ok_or("URL sin host")?.trim_matches(['[', ']']).to_string();
    let port = url.port_or_known_default().unwrap_or(80);
    let addrs: Vec<std::net::SocketAddr> =
        tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host((host.as_str(), port)))
            .await
            .map_err(|_| "El servidor de la radio no responde".to_string())?
            .map_err(|_| "No se encontro el servidor de la radio".to_string())?
            .collect();
    if addrs.is_empty() || !addrs.iter().all(|a| crate::netguard::is_public_ip(a.ip())) {
        return Err("Direccion no permitida (red local)".to_string());
    }
    Ok(url.to_string())
}

/// URL lista para mpv (o None si la radio no existe o la URL no pasa el filtro).
/// Anota tambien la reproduccion para «Recientes».
pub(super) async fn station_stream_url(state: &AppState, uuid: &str) -> Option<String> {
    let id = uuid.to_string();
    let station = crate::db::bg(&state.db, move |c| load_station(c, &id)).await.ok()?.ok()??;
    match validate_stream_url(&station.url).await {
        Ok(url) => {
            let id = uuid.to_string();
            let _ = crate::db::bg(&state.db, move |c| {
                c.execute(
                    "UPDATE music_stations SET last_played_at = ?2, play_count = play_count + 1 WHERE uuid = ?1",
                    params![id, now_str()],
                )
            })
            .await;
            Some(url)
        }
        Err(e) => {
            eprintln!("[radios] {} no reproducible: {e}", station.name);
            None
        }
    }
}

/// Pista de una radio guardada (para /api/music/play con id `radio:...`)
pub(super) async fn radio_track(state: &AppState, id: &str) -> Result<MusicTrack, ApiError> {
    let uuid = id.strip_prefix(RADIO_PREFIX).unwrap_or(id);
    let station = ensure_station(state, uuid).await?;
    Ok(station_track(&station))
}

/// Titulo que anuncia la radio (metadata ICY), via el socket de mpv
pub(super) async fn now_playing_title() -> Option<String> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let fut = async {
        let mut sock = tokio::net::UnixStream::connect(MPV_SOCKET).await.ok()?;
        sock.write_all(b"{ \"command\": [\"get_property\", \"metadata/by-key/icy-title\"], \"request_id\": 7 }\n")
            .await
            .ok()?;
        let mut lines = BufReader::new(sock).lines();
        // mpv tambien manda eventos por el socket: buscar la respuesta a nuestra peticion
        while let Ok(Some(line)) = lines.next_line().await {
            let v: serde_json::Value = serde_json::from_str(&line).ok()?;
            if v.get("request_id").and_then(|r| r.as_i64()) == Some(7) {
                let title = v.get("data")?.as_str()?.trim();
                return (!title.is_empty()).then(|| take_chars(title, 200));
            }
        }
        None
    };
    tokio::time::timeout(Duration::from_millis(400), fut).await.ok().flatten()
}

// --- Handlers ---

#[derive(Debug, Deserialize)]
pub struct StationSearch {
    #[serde(default)]
    pub country: String,
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub offset: u32,
}

/// GET /api/music/radios/search?country=CL&q=&tag=&offset= - Busca en el directorio
/// (pais vacio = todo el mundo). Ordena por popularidad y omite las caidas.
pub async fn search_stations(
    State(state): State<AppState>,
    Query(p): Query<StationSearch>,
) -> Result<Json<Vec<Station>>, ApiError> {
    let country = p.country.trim().to_ascii_uppercase();
    if !country.is_empty() && (country.len() != 2 || !country.chars().all(|c| c.is_ascii_alphabetic())) {
        return Err(bad("Pais no valido"));
    }
    let q = take_chars(p.q.trim(), 80);
    let tag = take_chars(p.tag.trim(), 40).to_lowercase();
    let mut url = reqwest::Url::parse("https://x/json/stations/search").expect("url fija");
    {
        let mut qp = url.query_pairs_mut();
        if !country.is_empty() {
            qp.append_pair("countrycode", &country);
        }
        if !q.is_empty() {
            qp.append_pair("name", &q);
        }
        if !tag.is_empty() {
            qp.append_pair("tag", &tag);
        }
        qp.append_pair("order", "clickcount")
            .append_pair("reverse", "true")
            .append_pair("hidebroken", "true")
            .append_pair("limit", &SEARCH_LIMIT.to_string())
            .append_pair("offset", &p.offset.min(5000).to_string());
    }
    let path = format!("{}?{}", url.path(), url.query().unwrap_or_default());
    let mut stations = parse_stations(directory_get(&path, SEARCH_TTL).await?);
    // el directorio repite estaciones (misma radio subida varias veces)
    let mut seen = std::collections::HashSet::new();
    stations.retain(|s| seen.insert((s.name.to_lowercase(), s.url.clone())));
    let favs = db_op(&state.db, favorite_uuids).await?;
    for s in &mut stations {
        if let Some(by) = favs.get(&s.uuid) {
            s.favorite = true;
            s.favorited_by = by.clone();
        }
    }
    Ok(Json(stations))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Country {
    pub code: String,
    pub name: String,
    pub stations: u32,
}

/// GET /api/music/radios/countries - Paises con radios (cache de un dia)
pub async fn list_countries() -> Result<Json<Vec<Country>>, ApiError> {
    let v = directory_get("/json/countries?order=stationcount&reverse=true&hidebroken=true", COUNTRIES_TTL).await?;
    let list = v
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let code = c.get("iso_3166_1")?.as_str()?.to_ascii_uppercase();
                    let stations = c.get("stationcount")?.as_u64()? as u32;
                    (code.len() == 2 && stations > 0).then(|| Country {
                        name: take_chars(c.get("name").and_then(|n| n.as_str()).unwrap_or(&code), 80),
                        code,
                        stations,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Json(list))
}

#[derive(Debug, Serialize)]
pub struct SavedStations {
    pub favorites: Vec<Station>,
    pub recent: Vec<Station>,
}

/// GET /api/music/radios/saved - Favoritas del laboratorio y escuchadas hace poco
pub async fn saved_stations(State(state): State<AppState>) -> Result<Json<SavedStations>, ApiError> {
    let saved = db_op(&state.db, |c| {
        let list = |sql: &str| -> Result<Vec<Station>, String> {
            let mut stmt = c.prepare(sql).map_err(|e| e.to_string())?;
            let rows = stmt.query_map([], row).map_err(|e| e.to_string())?;
            rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
        };
        Ok(SavedStations {
            favorites: list(&format!("{SELECT} WHERE favorite = 1 ORDER BY name COLLATE NOCASE"))?,
            recent: list(&format!(
                "{SELECT} WHERE favorite = 0 AND last_played_at IS NOT NULL ORDER BY last_played_at DESC LIMIT 8"
            ))?,
        })
    })
    .await?;
    Ok(Json(saved))
}

#[derive(Debug, Deserialize)]
pub struct StationRef {
    pub uuid: String,
    #[serde(default)]
    pub force: bool,
}

/// POST /api/music/radios/play - Pone una radio (o la agrega a la cola, como una cancion)
pub async fn play_station(
    State(state): State<AppState>,
    Extension(session): Extension<SessionInfo>,
    Json(req): Json<StationRef>,
) -> Result<Json<MusicState>, ApiError> {
    let station = ensure_station(&state, req.uuid.trim()).await?;
    validate_stream_url(&station.url).await.map_err(bad)?;
    let id = format!("{RADIO_PREFIX}{}", station.uuid);
    play(State(state), Extension(session), Json(PlayRequest { id, force: req.force })).await
}

/// POST /api/music/radios/favorites - Agrega a las favoritas del laboratorio
pub async fn add_favorite(
    State(state): State<AppState>,
    Extension(session): Extension<SessionInfo>,
    Json(req): Json<StationRef>,
) -> Result<Json<Station>, ApiError> {
    let station = ensure_station(&state, req.uuid.trim()).await?;
    let (uuid, user) = (station.uuid.clone(), session.username.clone());
    let saved = db_op(&state.db, move |c| {
        c.execute(
            "UPDATE music_stations SET favorite = 1, favorited_by = ?2, favorited_at = ?3 WHERE uuid = ?1 AND favorite = 0",
            params![uuid, user, now_str()],
        )
        .map_err(|e| e.to_string())?;
        load_station(c, &uuid)
    })
    .await?
    .unwrap_or(station);
    state.log_activity("musica", &format!("Radio favorita: {}", saved.name), &session.username).await;
    publish(&state);
    Ok(Json(saved))
}

/// DELETE /api/music/radios/favorites/{uuid} - Quita de favoritas (quien la puso o Gestionar)
pub async fn remove_favorite(
    State(state): State<AppState>,
    Extension(session): Extension<SessionInfo>,
    Path(uuid): Path<String>,
) -> Result<StatusCode, ApiError> {
    if !valid_uuid(&uuid) {
        return Err(bad("Radio no valida"));
    }
    let id = uuid.clone();
    let station = db_op(&state.db, move |c| load_station(c, &id))
        .await?
        .filter(|s| s.favorite)
        .ok_or((StatusCode::NOT_FOUND, "No esta en favoritas".to_string()))?;
    let own = station.favorited_by.as_deref() == Some(session.username.as_str());
    if !own && !session.can("music", Level::Gestionar) {
        return Err((StatusCode::FORBIDDEN, "Solo quien la agrego o un gestor de Musica puede quitarla".to_string()));
    }
    db_op(&state.db, move |c| {
        c.execute(
            "UPDATE music_stations SET favorite = 0, favorited_by = NULL, favorited_at = NULL WHERE uuid = ?1",
            params![uuid],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    })
    .await?;
    state.log_activity("musica", &format!("Quito radio favorita: {}", station.name), &session.username).await;
    publish(&state);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
pub struct CustomStation {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub favicon: String,
}

/// POST /api/music/radios/custom - Radio propia por URL (Gestionar): queda en favoritas
pub async fn add_custom(
    State(state): State<AppState>,
    Extension(session): Extension<SessionInfo>,
    Json(req): Json<CustomStation>,
) -> Result<Json<Station>, ApiError> {
    let name = clean(Some(req.name), 120);
    if name.is_empty() {
        return Err(bad("Falta el nombre"));
    }
    if req.url.trim().len() > 1000 {
        return Err(bad("URL demasiado larga"));
    }
    let url = validate_stream_url(&req.url).await.map_err(bad)?;
    let station = Station {
        uuid: format!("{CUSTOM_PREFIX}{}", uuid::Uuid::new_v4()),
        name,
        url,
        favicon: clean_link(Some(req.favicon)),
        custom: true,
        favorite: true,
        favorited_by: Some(session.username.clone()),
        ..Default::default()
    };
    let (s, user) = (station.clone(), session.username.clone());
    db_op(&state.db, move |c| {
        upsert_station(c, &s)?;
        c.execute(
            "UPDATE music_stations SET favorite = 1, favorited_by = ?2, favorited_at = ?3 WHERE uuid = ?1",
            params![s.uuid, user, now_str()],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    })
    .await?;
    state.log_activity("musica", &format!("Radio propia: {}", station.name), &session.username).await;
    publish(&state);
    Ok(Json(station))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limpia_datos_del_directorio() {
        let rb: RbStation = serde_json::from_value(serde_json::json!({
            "stationuuid": "87f2460d-5531-4a68-bead-de1fd063f77e",
            "name": "     Radio Mix 360        |",
            "url": "https://a.example/stream",
            "url_resolved": "",
            "favicon": "javascript:alert(1)",
            "country": "Chile", "countrycode": "cl", "state": null,
            "tags": "", "codec": "MP3", "bitrate": 192
        }))
        .unwrap();
        let s = rb.into_station().unwrap();
        assert_eq!(s.name, "Radio Mix 360");
        assert_eq!(s.url, "https://a.example/stream");
        assert_eq!(s.favicon, "");
        assert_eq!(s.countrycode, "CL");
        assert_eq!(station_subtitle(&s), "Radio · Chile");
        assert_eq!(station_track(&s).id, "radio:87f2460d-5531-4a68-bead-de1fd063f77e");
    }

    #[test]
    fn uuid_valido() {
        assert!(valid_uuid("87f2460d-5531-4a68-bead-de1fd063f77e"));
        assert!(!valid_uuid(""));
        assert!(!valid_uuid("../etc"));
        assert!(!valid_uuid("a&b=c"));
        // el directorio no puede colar una radio "propia"
        let rb: RbStation = serde_json::from_value(serde_json::json!({
            "stationuuid": "custom-x", "name": "X", "url": "https://a.example/s"
        }))
        .unwrap();
        assert!(rb.into_station().is_none());
    }

    #[tokio::test]
    async fn stream_solo_a_internet() {
        assert!(validate_stream_url("http://127.0.0.1:8000/live").await.is_err());
        assert!(validate_stream_url("http://192.168.1.10/live").await.is_err());
        assert!(validate_stream_url("http://localhost/live").await.is_err());
        assert!(validate_stream_url("file:///etc/passwd").await.is_err());
        assert!(validate_stream_url("http://[::1]/x").await.is_err());
    }
}
