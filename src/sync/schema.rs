use crate::error::{JellyError, Result};
use crate::jellyfin::JellyfinClient;
use crate::jellyfin::types::JellyfinItem;
use rusqlite::{Connection, params};
use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};

/// Real CoreELEC / Kodi 22 `MyVideos149` schema (tables + indexes + version row).
/// Slimmer hand-rolled schemas lack `version` and cause Kodi to error on open.
const SCHEMA: &str = include_str!("myvideos149.sql");

/// Kodi system "Standard" video version type (MyVideos ≥121 / Omega+).
const VIDEO_VERSION_ID_DEFAULT: i64 = 40400;

/// Detected capabilities of a Kodi `MyVideos*.db` schema (21 `131`, 22 `149`–`150`, 23 `154`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaCaps {
    pub version: i64,
    pub has_tvshow_tagline: bool,
    pub has_movie_premiered: bool,
    pub has_seasons_plot: bool,
    pub video_asset_type_version: i64,
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&pragma)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name.eq_ignore_ascii_case(column) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Inspect Kodi `MyVideos` schema version and optional column capabilities.
pub fn inspect_schema_caps(conn: &Connection) -> Result<SchemaCaps> {
    let version = match conn.query_row("SELECT idVersion FROM version LIMIT 1", [], |r| {
        r.get::<_, i64>(0)
    }) {
        Ok(v) => v,
        Err(rusqlite::Error::QueryReturnedNoRows) => 149,
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg))) if msg.contains("no such table") => {
            149
        }
        Err(e) => return Err(e.into()),
    };
    let has_tvshow_tagline = table_has_column(conn, "tvshow", "tagLine")?;
    let has_movie_premiered = table_has_column(conn, "movie", "premiered")?;
    let has_seasons_plot = table_has_column(conn, "seasons", "plot")?;
    // MyVideos149+ (Piers): VideoAssetType::VERSION == 1 (was 0 on Omega / MyVideos131).
    let video_asset_type_version = if version >= 149 { 1 } else { 0 };
    Ok(SchemaCaps {
        version,
        has_tvshow_tagline,
        has_movie_premiered,
        has_seasons_plot,
        video_asset_type_version,
    })
}

#[derive(Debug, Clone, Default)]
struct ShowIdentity {
    year: Option<i32>,
    providers: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct MapEntry {
    pub jellyfin_id: String,
    pub kind: String,
    pub kodi_id: i64,
    pub file_id: i64,
}

pub struct FkCache {
    pub caps: SchemaCaps,
    actors: FxHashMap<String, i64>,
    genres: FxHashMap<String, i64>,
    studios: FxHashMap<String, i64>,
    tags: FxHashMap<String, i64>,
    countries: FxHashMap<String, i64>,
    shows: FxHashMap<String, i64>, // jellyfin series id -> idShow
    shows_by_title: FxHashMap<String, Vec<i64>>, // lowercased series title -> every idShow with that name
    show_identity: FxHashMap<i64, ShowIdentity>,
    seasons: FxHashMap<String, i64>,
    seasons_by_show_and_num: FxHashMap<(i64, i32), i64>, // (idShow, season_num) -> idSeason
    movies: FxHashMap<String, i64>,
    boxsets: FxHashMap<String, i64>,
    /// Kodi idShow -> series IMDB (`tt…`). Episodes inherit this even on delta sync.
    show_imdb: FxHashMap<i64, String>,
    map_rows: Vec<MapEntry>,
    sibling_rows: Vec<(String, String)>,
    pending_versions: Vec<JellyfinItem>,
    next_actor: i64,
    next_genre: i64,
    next_studio: i64,
    next_tag: i64,
    next_country: i64,
    next_file: i64,
    next_movie: i64,
    next_show: i64,
    next_season: i64,
    next_episode: i64,
    next_set: i64,
    next_rating: i64,
    next_uniqueid: i64,
    movie_path_id: i64,
    tv_path_id: i64,
}

fn clone_target_schema(staging: &Connection, target: &Path) -> Result<bool> {
    let src = Connection::open_with_flags(target, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    src.busy_timeout(std::time::Duration::from_secs(5))?;
    let has_version = match src.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='version'",
        [],
        |_| Ok(true),
    ) {
        Ok(found) => found,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if !has_version {
        return Ok(false);
    }
    let ddls: Vec<String> = {
        let mut stmt = src.prepare(
            "SELECT sql FROM sqlite_master
             WHERE sql IS NOT NULL
               AND name NOT LIKE 'sqlite_%'
               AND type IN ('table', 'index', 'trigger', 'view')
             ORDER BY CASE type
                 WHEN 'table' THEN 0
                 WHEN 'index' THEN 1
                 WHEN 'trigger' THEN 2
                 WHEN 'view' THEN 3
             END",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let version_row: Option<(i64, Option<i64>)> = match src.query_row(
        "SELECT idVersion, iCompressCount FROM version LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ) {
        Ok(row) => Some(row),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(e.into()),
    };
    for ddl in ddls {
        staging.execute_batch(&ddl)?;
    }
    if let Some((ver, comp)) = version_row {
        staging.execute(
            "INSERT INTO version (idVersion, iCompressCount) VALUES (?1, ?2)",
            params![ver, comp],
        )?;
    }
    Ok(true)
}

/// Open a fresh staging DB for fast bulk loading, cloning `target`'s schema
/// and `version` row when available or falling back to bundled `myvideos149.sql`.
pub fn open_staging_db(staging: &Path, target: Option<&Path>) -> Result<(Connection, SchemaCaps)> {
    let conn = Connection::open(staging)?;
    // Staging-only: maximize eMMC write throughput. Restored in finalize_staging_db
    // before Kodi opens the swapped DB.
    conn.execute_batch(
        "PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         PRAGMA cache_size = -65536;
         PRAGMA temp_store = MEMORY;
         PRAGMA mmap_size = 268435456;",
    )?;
    let cloned = match target {
        Some(t) if t.exists() => clone_target_schema(&conn, t)?,
        _ => false,
    };
    if !cloned {
        conn.execute_batch(SCHEMA)?;
    }
    let caps = inspect_schema_caps(&conn)?;
    Ok((conn, caps))
}

pub fn open_fresh_db(path: &Path) -> Result<Connection> {
    open_staging_db(path, None).map(|(conn, _)| conn)
}

/// Return staging DB to Kodi-safe journal/sync settings before swap.
pub fn finalize_staging_db(conn: &mut Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_movie_c00 ON movie (c00);
         CREATE INDEX IF NOT EXISTS idx_tvshow_c00 ON tvshow (c00);
         CREATE INDEX IF NOT EXISTS idx_episode_c00 ON episode (c00);
         PRAGMA journal_mode = DELETE;
         PRAGMA synchronous = NORMAL;
         PRAGMA optimize;",
    )?;
    Ok(())
}

impl FkCache {
    pub fn init(conn: &Connection) -> Result<Self> {
        let caps = inspect_schema_caps(conn)?;
        conn.execute(
            "INSERT OR IGNORE INTO path (idPath, strPath, strContent, strScraper) VALUES (1, 'plugin://plugin.video.jellykodi/movies/', 'movies', 'metadata.local')",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO path (idPath, strPath, strContent, strScraper, useFolderNames) VALUES (2, 'plugin://plugin.video.jellykodi/tvshows/', 'tvshows', 'metadata.local', 1)",
            [],
        )?;
        // Kodi's CGUIWindowVideoBase::OnItemInfo silently returns early for episodes whose
        // tvshows root path has useFolderNames unset/0 (!settings.parent_name_root); upgrade
        // pre-existing DBs too on resume/init.
        conn.execute(
            "UPDATE path SET useFolderNames = 1 WHERE idPath = 2 AND COALESCE(useFolderNames, 0) != 1",
            [],
        )?;
        // Required for movie_view INNER JOIN on MyVideos150 — without this, movies are invisible.
        conn.execute(
            "INSERT OR IGNORE INTO videoversiontype (id, name, owner, itemType) VALUES (?1, 'Standard', 0, ?2)",
            params![VIDEO_VERSION_ID_DEFAULT, caps.video_asset_type_version],
        )?;
        Ok(Self {
            caps,
            actors: FxHashMap::default(),
            genres: FxHashMap::default(),
            studios: FxHashMap::default(),
            tags: FxHashMap::default(),
            countries: FxHashMap::default(),
            shows: FxHashMap::default(),
            shows_by_title: FxHashMap::default(),
            show_identity: FxHashMap::default(),
            seasons: FxHashMap::default(),
            seasons_by_show_and_num: FxHashMap::default(),
            movies: FxHashMap::default(),
            boxsets: FxHashMap::default(),
            show_imdb: FxHashMap::default(),
            map_rows: Vec::new(),
            sibling_rows: Vec::new(),
            pending_versions: Vec::new(),
            next_actor: 1,
            next_genre: 1,
            next_studio: 1,
            next_tag: 1,
            next_country: 1,
            next_file: 1,
            next_movie: 1,
            next_show: 1,
            next_season: 1,
            next_episode: 1,
            next_set: 1,
            next_rating: 1,
            next_uniqueid: 1,
            movie_path_id: 1,
            tv_path_id: 2,
        })
    }

    pub fn movie_id(&self, jellyfin_id: &str) -> Option<i64> {
        self.movies.get(jellyfin_id).copied()
    }

    pub fn boxset_pairs(&self) -> Vec<(String, i64)> {
        self.boxsets.iter().map(|(k, v)| (k.clone(), *v)).collect()
    }

    pub fn take_map(&mut self) -> Vec<MapEntry> {
        std::mem::take(&mut self.map_rows)
    }

    pub fn take_siblings(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.sibling_rows)
    }

    /// Continue numbering and name tables on a database Kodi already has open.
    pub fn resume(conn: &Connection) -> Result<Self> {
        let mut cache = Self::init(conn)?;
        cache.next_file = max_plus(conn, "SELECT COALESCE(MAX(idFile),0) FROM files")?;
        cache.next_movie = max_plus(conn, "SELECT COALESCE(MAX(idMovie),0) FROM movie")?;
        cache.next_show = max_plus(conn, "SELECT COALESCE(MAX(idShow),0) FROM tvshow")?;
        cache.next_season = max_plus(conn, "SELECT COALESCE(MAX(idSeason),0) FROM seasons")?;
        cache.next_episode = max_plus(conn, "SELECT COALESCE(MAX(idEpisode),0) FROM episode")?;
        cache.next_set = max_plus(conn, "SELECT COALESCE(MAX(idSet),0) FROM sets")?;
        cache.next_rating = max_plus(conn, "SELECT COALESCE(MAX(rating_id),0) FROM rating")?;
        cache.next_uniqueid = max_plus(conn, "SELECT COALESCE(MAX(uniqueid_id),0) FROM uniqueid")?;
        load_name_map(
            conn,
            "SELECT genre_id, name FROM genre",
            &mut cache.genres,
            &mut cache.next_genre,
        )?;
        load_name_map(
            conn,
            "SELECT studio_id, name FROM studio",
            &mut cache.studios,
            &mut cache.next_studio,
        )?;
        load_name_map(
            conn,
            "SELECT tag_id, name FROM tag",
            &mut cache.tags,
            &mut cache.next_tag,
        )?;
        load_name_map(
            conn,
            "SELECT country_id, name FROM country",
            &mut cache.countries,
            &mut cache.next_country,
        )?;
        load_name_map(
            conn,
            "SELECT actor_id, name FROM actor",
            &mut cache.actors,
            &mut cache.next_actor,
        )?;
        let mut stmt = conn.prepare(
            "SELECT media_id, value FROM uniqueid WHERE media_type='tvshow' AND type='imdb'",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (show_id, imdb) = row?;
            cache.show_imdb.insert(show_id, imdb);
        }
        let mut stmt = conn.prepare("SELECT idShow, c00, COALESCE(c05, '') FROM tvshow")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (show_id, title, premiered) = row?;
            let key = title.trim().to_lowercase();
            if !key.is_empty() {
                remember_show_title(&mut cache, &key, show_id);
            }
            if let Some(year) = year_from_premiered(&premiered) {
                cache.show_identity.entry(show_id).or_default().year = Some(year);
            }
        }
        let mut stmt =
            conn.prepare("SELECT media_id, type, value FROM uniqueid WHERE media_type='tvshow'")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (show_id, kind, value) = row?;
            let kind = kind.to_ascii_lowercase();
            if kind.is_empty() || value.is_empty() {
                continue;
            }
            let ident = cache.show_identity.entry(show_id).or_default();
            if !ident.providers.iter().any(|(k, _)| k == &kind) {
                ident.providers.push((kind, value));
            }
        }
        let mut stmt = conn.prepare("SELECT idSeason, idShow, season FROM seasons")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i32>(2)?,
            ))
        })?;
        for row in rows {
            let (season_id, show_id, num) = row?;
            cache
                .seasons_by_show_and_num
                .entry((show_id, num))
                .or_insert(season_id);
        }
        Ok(cache)
    }
}

fn max_plus(conn: &Connection, sql: &str) -> Result<i64> {
    let n: i64 = conn.query_row(sql, [], |r| r.get(0))?;
    Ok(n + 1)
}

fn load_name_map(
    conn: &Connection,
    sql: &str,
    map: &mut FxHashMap<String, i64>,
    next: &mut i64,
) -> Result<()> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut max_id = 0i64;
    for row in rows {
        let (id, name) = row?;
        max_id = max_id.max(id);
        map.insert(name, id);
    }
    *next = max_id + 1;
    Ok(())
}

pub fn bulk_insert_items(
    conn: &mut Connection,
    cache: &mut FkCache,
    client: &JellyfinClient,
    items: &[JellyfinItem],
    cast_limit: usize,
) -> Result<()> {
    let tx = conn.transaction()?;
    {
        for item in items {
            match item.item_type.as_str() {
                "Movie" => insert_movie(&tx, cache, client, item, cast_limit)?,
                "Series" => insert_series(&tx, cache, client, item, cast_limit)?,
                "Season" => insert_season(&tx, cache, client, item)?,
                "Episode" => insert_episode(&tx, cache, client, item, cast_limit)?,
                "BoxSet" => insert_boxset(&tx, cache, client, item)?,
                _ => {}
            }
        }
        let pending = std::mem::take(&mut cache.pending_versions);
        for item in pending {
            let primary = item.primary_version_id.clone().unwrap_or_default();
            if let Some(movie_id) = cache.movies.get(&primary).copied() {
                insert_alternate_file(&tx, cache, client, &item, movie_id)?;
            } else {
                insert_movie(&tx, cache, client, &item, cast_limit)?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

fn filename_owns(filename: &str, jellyfin_id: &str) -> bool {
    let Some((_, query)) = filename.split_once('?') else {
        return false;
    };
    query
        .split('&')
        .any(|part| part == format!("id={jellyfin_id}"))
}

fn source_id_from_filename(filename: &str) -> Option<String> {
    let (_, query) = filename.split_once('?')?;
    query
        .split('&')
        .find_map(|part| part.strip_prefix("source=").map(str::to_string))
}

fn file_belongs_to(conn: &Connection, file_id: i64, jellyfin_id: &str) -> Result<bool> {
    match conn.query_row(
        "SELECT strFilename FROM files WHERE idFile=?1",
        params![file_id],
        |r| r.get::<_, String>(0),
    ) {
        Ok(name) => Ok(filename_owns(&name, jellyfin_id)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn play_url(item_id: &str, source_id: Option<&str>) -> String {
    match source_id {
        Some(source) if !source.is_empty() => {
            format!("plugin://plugin.video.jellykodi/?mode=play&id={item_id}&source={source}")
        }
        _ => format!("plugin://plugin.video.jellykodi/?mode=play&id={item_id}"),
    }
}

fn version_type_id_for_label(label: &str) -> i64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in label.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    100_000 + (hash % 800_000_000) as i64
}

fn ensure_version_type(
    tx: &rusqlite::Transaction<'_>,
    source: &crate::jellyfin::types::MediaSource,
    item_type: i64,
) -> Result<i64> {
    let label = source.version_label();
    ensure_custom_version_type(tx, &label, item_type)
}

fn ensure_custom_version_type(
    tx: &rusqlite::Transaction<'_>,
    label: &str,
    item_type: i64,
) -> Result<i64> {
    let mut id = version_type_id_for_label(label);
    for _ in 0..65_536 {
        match tx.query_row(
            "SELECT name FROM videoversiontype WHERE id=?1",
            params![id],
            |r| r.get::<_, String>(0),
        ) {
            Ok(existing) if existing == label => return Ok(id),
            Ok(_) => {
                id = 100_000 + ((id - 100_000 + 1) % 800_000_000);
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                tx.execute(
                    "INSERT INTO videoversiontype (id, name, owner, itemType) VALUES (?1, ?2, 0, ?3)",
                    params![id, label, item_type],
                )?;
                return Ok(id);
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(crate::error::JellyError::Other(format!(
        "exhausted videoversiontype probe slots for {label:?}"
    )))
}

fn insert_movie(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    client: &JellyfinClient,
    item: &JellyfinItem,
    cast_limit: usize,
) -> Result<()> {
    if let Some(pid) = &item.primary_version_id
        && pid != &item.id
    {
        if let Some(movie_id) = cache.movies.get(pid).copied() {
            insert_alternate_file(tx, cache, client, item, movie_id)?;
            return Ok(());
        }
        cache.pending_versions.push(item.clone());
        return Ok(());
    }
    let file_id = cache.next_file;
    cache.next_file += 1;
    let movie_id = cache.next_movie;
    cache.next_movie += 1;
    let sources = item.media_sources.clone().unwrap_or_default();
    let default_source = sources.iter().max_by_key(|s| s.playback_rank());
    let filename = play_url(
        &item.id,
        default_source
            .filter(|_| sources.len() > 1)
            .map(|s| s.id.as_str()),
    );
    let (play_count, last_played, pos) = userdata(item);
    let duration = item.runtime_ticks.unwrap_or(0) / 10_000_000;
    let date_added = item_date_added(item);
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO files (idFile, idPath, strFilename, playCount, lastPlayed, dateAdded) VALUES (?1,?2,?3,?4,?5,?6)",
        )?;
        stmt.execute(params![
            file_id,
            cache.movie_path_id,
            filename,
            play_count,
            last_played,
            date_added
        ])?;
    }
    let genres = join_list(item.genres.as_deref());
    let studios = join_named(item.studios.as_deref());
    let writers = people_named(item, "Writer");
    let directors = people_named(item, "Director");
    let countries = join_list(item.production_locations.as_deref());
    let trailer = trailer_url(item);
    let sort = item.sort_name.clone().unwrap_or_else(|| item.name.clone());
    let short_plot: String = item
        .overview
        .as_deref()
        .unwrap_or("")
        .chars()
        .take(255)
        .collect();
    let rating_id = insert_rating(tx, cache, movie_id, "movie", item)?;
    let uniqueid_id = insert_uniqueid(tx, cache, movie_id, "movie", item)?;
    {
        if cache.caps.has_movie_premiered {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO movie (idMovie, idFile, c00, c01, c02, c03, c04, c05, c06, c07, c09, c10, c11, c12, c14, c15, c16, c18, c19, c21, premiered) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",
            )?;
            stmt.execute(params![
                movie_id,
                file_id,
                item.name,
                item.overview.as_deref().unwrap_or(""),
                short_plot,
                item.tagline(),
                item.vote_count.unwrap_or(0).to_string(),
                rating_id.map(|id| id.to_string()).unwrap_or_default(),
                writers,
                item.year.unwrap_or(0).to_string(),
                uniqueid_id.map(|id| id.to_string()).unwrap_or_default(),
                sort,
                duration.to_string(),
                item.mpaa.as_deref().unwrap_or(""),
                genres,
                directors,
                item.display_original_title(),
                studios,
                trailer,
                countries,
                item.premiered.as_deref().unwrap_or("")
            ])?;
        } else {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO movie (idMovie, idFile, c00, c01, c02, c03, c04, c05, c06, c07, c09, c10, c11, c12, c14, c15, c16, c18, c19, c21) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)",
            )?;
            stmt.execute(params![
                movie_id,
                file_id,
                item.name,
                item.overview.as_deref().unwrap_or(""),
                short_plot,
                item.tagline(),
                item.vote_count.unwrap_or(0).to_string(),
                rating_id.map(|id| id.to_string()).unwrap_or_default(),
                writers,
                item.year.unwrap_or(0).to_string(),
                uniqueid_id.map(|id| id.to_string()).unwrap_or_default(),
                sort,
                duration.to_string(),
                item.mpaa.as_deref().unwrap_or(""),
                genres,
                directors,
                item.display_original_title(),
                studios,
                trailer,
                countries
            ])?;
        }
    }
    let default_type = if sources.len() > 1 {
        default_source
            .map(|s| ensure_version_type(tx, s, cache.caps.video_asset_type_version))
            .transpose()?
            .unwrap_or(VIDEO_VERSION_ID_DEFAULT)
    } else {
        VIDEO_VERSION_ID_DEFAULT
    };
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO videoversion (idFile, idMedia, media_type, itemType, idType) VALUES (?1,?2,'movie',?3,?4)",
        )?;
        stmt.execute(params![
            file_id,
            movie_id,
            cache.caps.video_asset_type_version,
            default_type
        ])?;
    }
    insert_art(tx, movie_id, "movie", client, item)?;
    let default_streams = default_source
        .and_then(|s| s.media_streams.clone())
        .or_else(|| item.media_streams.clone());
    if let Some(ref streams) = default_streams {
        insert_streamdetails(tx, file_id, streams, duration)?;
    }
    if sources.len() > 1 {
        let default_id = default_source.map(|s| s.id.as_str()).unwrap_or("");
        let path_id = cache.movie_path_id;
        for source in sources
            .iter()
            .filter(|s| !s.id.eq_ignore_ascii_case(default_id))
        {
            insert_source_file(
                tx,
                cache,
                &item.id,
                movie_id,
                source,
                duration,
                path_id,
                "movie",
                &date_added,
            )?;
        }
    }
    if pos > 0 && duration > 0 {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO bookmark (idFile, timeInSeconds, totalTimeInSeconds, player, type) VALUES (?1,?2,?3,'VideoPlayer',1)",
        )?;
        stmt.execute(params![file_id, pos as f64, duration as f64])?;
    }
    insert_cast(tx, cache, item, movie_id, "movie", cast_limit)?;
    link_crew(tx, cache, item, movie_id, "movie")?;
    link_names(
        tx,
        cache,
        item.genres.as_deref().unwrap_or(&[]),
        "genre",
        "genre_id",
        "genre_link",
        movie_id,
        "movie",
    )?;
    link_named_rows(tx, cache, item.studios.as_deref(), movie_id, "movie")?;
    link_names(
        tx,
        cache,
        item.tags.as_deref().unwrap_or(&[]),
        "tag",
        "tag_id",
        "tag_link",
        movie_id,
        "movie",
    )?;
    link_names(
        tx,
        cache,
        item.production_locations.as_deref().unwrap_or(&[]),
        "country",
        "country_id",
        "country_link",
        movie_id,
        "movie",
    )?;
    cache.movies.insert(item.id.clone(), movie_id);
    remember(cache, &item.id, "movie", movie_id, file_id);
    remember_siblings(cache, item);
    Ok(())
}

fn insert_series(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    client: &JellyfinClient,
    item: &JellyfinItem,
    cast_limit: usize,
) -> Result<()> {
    let genres = item
        .genres
        .as_ref()
        .map(|g| g.join(" / "))
        .unwrap_or_default();
    let studios = item
        .studios
        .as_ref()
        .map(|s| {
            s.iter()
                .map(|x| x.name.as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        })
        .unwrap_or_default();

    // Direct id matches always reuse the row. A title match reuses it only when year and
    // provider ids do not disagree, so HD/UHD copies and placeholders still merge while
    // distinct shows that share a name (1963 vs 2005 Doctor Who) stay separate.
    let title_key = item.name.trim().to_lowercase();
    let existing_show_id = cache.shows.get(&item.id).copied().or_else(|| {
        if title_key.is_empty() {
            return None;
        }
        cache.shows_by_title.get(&title_key).and_then(|ids| {
            ids.iter()
                .copied()
                .find(|show_id| !show_identity_conflicts(cache, *show_id, item))
        })
    });

    if let Some(show_id) = existing_show_id {
        cache.shows.insert(item.id.clone(), show_id);
        remember_show_title(cache, &title_key, show_id);
        remember_show_identity(cache, show_id, item);
        tx.execute(
            "DELETE FROM rating WHERE media_id=?1 AND media_type='tvshow'",
            params![show_id],
        )?;
        let rating_id = insert_rating(tx, cache, show_id, "tvshow", item)?;
        let providers_present = item
            .provider_ids
            .as_ref()
            .and_then(|v| v.as_object())
            .is_some_and(|obj| !obj.is_empty());
        let (guide, uniqueid_text) = if providers_present {
            let pairs = provider_pairs(item);
            let guide = episode_guide_json(&pairs);
            let uniqueid_id = insert_uniqueid_pairs(tx, cache, show_id, "tvshow", &pairs)?;
            if let Some(imdb) = pairs
                .iter()
                .find(|(k, _)| k == "imdb")
                .map(|(_, v)| v.clone())
            {
                cache.show_imdb.insert(show_id, imdb.clone());
                backfill_episode_imdb(tx, cache, show_id, &imdb)?;
            } else {
                cache.show_imdb.remove(&show_id);
            }
            (
                guide,
                uniqueid_id.map(|id| id.to_string()).unwrap_or_default(),
            )
        } else {
            let kept: (String, String) = tx.query_row(
                "SELECT COALESCE(NULLIF(c10, ''), '{}'), COALESCE(c12, '') FROM tvshow WHERE idShow=?1",
                params![show_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            kept
        };
        let original = item.display_original_title();
        let sort = item.sort_name.clone().unwrap_or_else(|| item.name.clone());
        let trailer = trailer_url(item);
        let tagline = item.tagline();
        {
            if cache.caps.has_tvshow_tagline {
                let mut stmt = tx.prepare_cached(
                    "UPDATE tvshow SET c00=?1, c01=?2, c02=?3, c04=?4, c05=?5, c08=?6, c09=?7, c10=?8, c12=?9, c13=?10, c14=?11, c15=?12, c16=?13, tagLine=?14 WHERE idShow=?15",
                )?;
                stmt.execute(params![
                    item.name,
                    item.overview.as_deref().unwrap_or(""),
                    item.status.as_deref().unwrap_or(""),
                    rating_id.map(|id| id.to_string()).unwrap_or_default(),
                    item.premiered.as_deref().unwrap_or(""),
                    genres,
                    original,
                    guide,
                    uniqueid_text,
                    item.mpaa.as_deref().unwrap_or(""),
                    studios,
                    sort,
                    trailer,
                    tagline,
                    show_id
                ])?;
            } else {
                let mut stmt = tx.prepare_cached(
                    "UPDATE tvshow SET c00=?1, c01=?2, c02=?3, c04=?4, c05=?5, c08=?6, c09=?7, c10=?8, c12=?9, c13=?10, c14=?11, c15=?12, c16=?13 WHERE idShow=?14",
                )?;
                stmt.execute(params![
                    item.name,
                    item.overview.as_deref().unwrap_or(""),
                    item.status.as_deref().unwrap_or(""),
                    rating_id.map(|id| id.to_string()).unwrap_or_default(),
                    item.premiered.as_deref().unwrap_or(""),
                    genres,
                    original,
                    guide,
                    uniqueid_text,
                    item.mpaa.as_deref().unwrap_or(""),
                    studios,
                    sort,
                    trailer,
                    show_id
                ])?;
            }
        }
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO tvshowlinkpath (idShow, idPath) VALUES (?1,?2)",
            )?;
            stmt.execute(params![show_id, cache.tv_path_id])?;
        }
        {
            let mut stmt =
                tx.prepare_cached("DELETE FROM art WHERE media_id=?1 AND media_type='tvshow'")?;
            stmt.execute(params![show_id])?;
        }
        insert_art(tx, show_id, "tvshow", client, item)?;
        clear_links(tx, show_id, "tvshow")?;
        cache.tags.clear();
        link_show_meta(tx, cache, item, show_id, cast_limit)?;
        remember(cache, &item.id, "tvshow", show_id, 0);
        return Ok(());
    }

    let show_id = cache.next_show;
    cache.next_show += 1;
    cache.shows.insert(item.id.clone(), show_id);
    remember_show_title(cache, &title_key, show_id);
    remember_show_identity(cache, show_id, item);
    let rating_id = insert_rating(tx, cache, show_id, "tvshow", item)?;
    let uniqueid_id = insert_uniqueid(tx, cache, show_id, "tvshow", item)?;
    {
        let guide = episode_guide_json(&provider_pairs(item));
        if cache.caps.has_tvshow_tagline {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO tvshow (idShow, c00, c01, c02, c04, c05, c08, c09, c10, c12, c13, c14, c15, c16, tagLine) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
            )?;
            stmt.execute(params![
                show_id,
                item.name,
                item.overview.as_deref().unwrap_or(""),
                item.status.as_deref().unwrap_or(""),
                rating_id.map(|id| id.to_string()).unwrap_or_default(),
                item.premiered.as_deref().unwrap_or(""),
                genres,
                item.display_original_title(),
                guide,
                uniqueid_id.map(|id| id.to_string()).unwrap_or_default(),
                item.mpaa.as_deref().unwrap_or(""),
                studios,
                item.sort_name.as_deref().unwrap_or(&item.name),
                trailer_url(item),
                item.tagline(),
            ])?;
        } else {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO tvshow (idShow, c00, c01, c02, c04, c05, c08, c09, c10, c12, c13, c14, c15, c16) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            )?;
            stmt.execute(params![
                show_id,
                item.name,
                item.overview.as_deref().unwrap_or(""),
                item.status.as_deref().unwrap_or(""),
                rating_id.map(|id| id.to_string()).unwrap_or_default(),
                item.premiered.as_deref().unwrap_or(""),
                genres,
                item.display_original_title(),
                guide,
                uniqueid_id.map(|id| id.to_string()).unwrap_or_default(),
                item.mpaa.as_deref().unwrap_or(""),
                studios,
                item.sort_name.as_deref().unwrap_or(&item.name),
                trailer_url(item),
            ])?;
        }
    }
    {
        let mut stmt = tx.prepare_cached(
            "INSERT OR IGNORE INTO tvshowlinkpath (idShow, idPath) VALUES (?1,?2)",
        )?;
        stmt.execute(params![show_id, cache.tv_path_id])?;
    }
    insert_art(tx, show_id, "tvshow", client, item)?;
    link_show_meta(tx, cache, item, show_id, cast_limit)?;
    remember(cache, &item.id, "tvshow", show_id, 0);
    Ok(())
}

fn insert_season(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    client: &JellyfinClient,
    item: &JellyfinItem,
) -> Result<()> {
    let Some(series_id) = &item.series_id else {
        return Ok(());
    };
    let show_id = match cache.shows.get(series_id).copied() {
        Some(id) => id,
        None => {
            // Try matching by series_name before minting a duplicate show row
            let matched = item.series_name.as_ref().and_then(|name| {
                cache
                    .shows_by_title
                    .get(&name.trim().to_lowercase())
                    .and_then(|ids| ids.first().copied())
            });
            if let Some(existing_id) = matched {
                cache.shows.insert(series_id.clone(), existing_id);
                existing_id
            } else {
                // Placeholder show row if series page not yet seen.
                let id = cache.next_show;
                cache.next_show += 1;
                cache.shows.insert(series_id.clone(), id);
                if let Some(name) = &item.series_name {
                    remember_show_title(cache, &name.trim().to_lowercase(), id);
                }
                {
                    let mut stmt = tx.prepare_cached(
                        "INSERT INTO tvshow (idShow, c00, c01, c05, c08, c10, c14) VALUES (?1,?2,'','','','{}','')",
                    )?;
                    stmt.execute(params![
                        id,
                        item.series_name.as_deref().unwrap_or("Unknown")
                    ])?;
                }
                {
                    let mut stmt = tx.prepare_cached(
                        "INSERT OR IGNORE INTO tvshowlinkpath (idShow, idPath) VALUES (?1,?2)",
                    )?;
                    stmt.execute(params![id, cache.tv_path_id])?;
                }
                id
            }
        }
    };

    // Jellyfin Season: IndexNumber is the season number; ParentIndexNumber is usually None.
    let num = item.index_number.or(item.parent_index).unwrap_or(0);

    // If season already exists for this show (e.g. from an alternate library version), reuse it
    if let Some(&existing_season_id) = cache.seasons_by_show_and_num.get(&(show_id, num)) {
        cache.seasons.insert(item.id.clone(), existing_season_id);
        return Ok(());
    }

    let season_id = cache.next_season;
    cache.next_season += 1;
    cache.seasons.insert(item.id.clone(), season_id);
    cache
        .seasons_by_show_and_num
        .insert((show_id, num), season_id);
    if cache.caps.has_seasons_plot {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO seasons (idSeason, idShow, season, name, plot) VALUES (?1,?2,?3,?4,?5)",
        )?;
        stmt.execute(params![
            season_id,
            show_id,
            num,
            item.name,
            item.overview.as_deref().unwrap_or("")
        ])?;
    } else {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO seasons (idSeason, idShow, season, name) VALUES (?1,?2,?3,?4)",
        )?;
        stmt.execute(params![season_id, show_id, num, item.name])?;
    }
    insert_art(tx, season_id, "season", client, item)?;
    remember(cache, &item.id, "season", season_id, 0);
    Ok(())
}

fn pick_default_source(
    sources: &[crate::jellyfin::types::MediaSource],
) -> Option<&crate::jellyfin::types::MediaSource> {
    sources
        .iter()
        .filter(|s| s.is_playable())
        .max_by_key(|s| s.playback_rank())
        .or_else(|| sources.iter().max_by_key(|s| s.playback_rank()))
}

fn insert_episode(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    client: &JellyfinClient,
    item: &JellyfinItem,
    cast_limit: usize,
) -> Result<()> {
    let file_id = cache.next_file;
    cache.next_file += 1;
    let ep_id = cache.next_episode;
    cache.next_episode += 1;
    let sources = item.media_sources.clone().unwrap_or_default();
    let default_source = pick_default_source(&sources);
    let filename = play_url(
        &item.id,
        default_source
            .filter(|_| sources.len() > 1)
            .map(|s| s.id.as_str()),
    );
    let (play_count, last_played, pos) = userdata(item);
    let duration = item.runtime_ticks.unwrap_or(0) / 10_000_000;
    let date_added = item_date_added(item);
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO files (idFile, idPath, strFilename, playCount, lastPlayed, dateAdded) VALUES (?1,?2,?3,?4,?5,?6)",
        )?;
        stmt.execute(params![
            file_id,
            cache.tv_path_id,
            filename,
            play_count,
            last_played,
            date_added
        ])?;
    }
    let show_id = item
        .series_id
        .as_ref()
        .and_then(|s| {
            cache.shows.get(s).copied().or_else(|| {
                item.series_name.as_ref().and_then(|name| {
                    cache
                        .shows_by_title
                        .get(&name.trim().to_lowercase())
                        .and_then(|ids| ids.first().copied())
                })
            })
        })
        .unwrap_or(0);
    let season_id = item
        .season_id
        .as_ref()
        .and_then(|s| cache.seasons.get(s).copied())
        .or_else(|| {
            let snum = item.parent_index.unwrap_or(0);
            cache.seasons_by_show_and_num.get(&(show_id, snum)).copied()
        })
        .unwrap_or(0);
    let duration_str = if duration > 0 {
        duration.to_string()
    } else {
        String::new()
    };
    let premiered = item.premiered.as_deref().unwrap_or("");
    let rating_id = insert_rating(tx, cache, ep_id, "episode", item)?;
    let ep_pairs = episode_provider_pairs(cache, show_id, item);
    let uniqueid_id = insert_uniqueid_pairs(tx, cache, ep_id, "episode", &ep_pairs)?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO episode (idEpisode, idFile, c00, c01, c03, c04, c05, c09, c10, c12, c13, c20, idShow, idSeason) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
        )?;
        stmt.execute(params![
            ep_id,
            file_id,
            item.name,
            item.overview.as_deref().unwrap_or(""),
            rating_id.map(|id| id.to_string()).unwrap_or_default(),
            people_named(item, "Writer"),
            premiered,
            duration_str,
            people_named(item, "Director"),
            item.parent_index.unwrap_or(0).to_string(),
            item.index_number.unwrap_or(0).to_string(),
            uniqueid_id.map(|id| id.to_string()).unwrap_or_default(),
            show_id,
            season_id
        ])?;
    }
    insert_art(tx, ep_id, "episode", client, item)?;
    let default_streams = default_source
        .and_then(|s| s.media_streams.clone())
        .or_else(|| item.media_streams.clone());
    if let Some(ref streams) = default_streams {
        insert_streamdetails(tx, file_id, streams, duration)?;
    }
    if !sources.is_empty() {
        let type_id = if sources.len() > 1 {
            default_source
                .map(|s| ensure_version_type(tx, s, cache.caps.video_asset_type_version))
                .transpose()?
                .unwrap_or(VIDEO_VERSION_ID_DEFAULT)
        } else {
            VIDEO_VERSION_ID_DEFAULT
        };
        tx.execute(
            "INSERT INTO videoversion (idFile, idMedia, media_type, itemType, idType) VALUES (?1,?2,'episode',?3,?4)",
            params![file_id, ep_id, cache.caps.video_asset_type_version, type_id],
        )?;
        if sources.len() > 1 {
            let default_id = default_source.map(|s| s.id.as_str()).unwrap_or("");
            let path_id = cache.tv_path_id;
            for source in sources
                .iter()
                .filter(|s| !s.id.eq_ignore_ascii_case(default_id))
            {
                insert_source_file(
                    tx,
                    cache,
                    &item.id,
                    ep_id,
                    source,
                    duration,
                    path_id,
                    "episode",
                    &date_added,
                )?;
            }
        }
    }
    if pos > 0 && duration > 0 {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO bookmark (idFile, timeInSeconds, totalTimeInSeconds, player, type) VALUES (?1,?2,?3,'VideoPlayer',1)",
        )?;
        stmt.execute(params![file_id, pos as f64, duration as f64])?;
    }
    if cast_limit > 0 {
        insert_cast(tx, cache, item, ep_id, "episode", cast_limit)?;
    }
    link_crew(tx, cache, item, ep_id, "episode")?;
    remember(cache, &item.id, "episode", ep_id, file_id);
    remember_siblings(cache, item);
    Ok(())
}

fn insert_boxset(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    client: &JellyfinClient,
    item: &JellyfinItem,
) -> Result<()> {
    let set_id = cache.next_set;
    cache.next_set += 1;
    {
        let mut stmt =
            tx.prepare_cached("INSERT INTO sets (idSet, strSet, strOverview) VALUES (?1,?2,?3)")?;
        stmt.execute(params![
            set_id,
            item.name,
            item.overview.as_deref().unwrap_or("")
        ])?;
    }
    insert_art(tx, set_id, "set", client, item)?;
    cache.boxsets.insert(item.id.clone(), set_id);
    remember(cache, &item.id, "set", set_id, 0);
    Ok(())
}

fn insert_rating(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    media_id: i64,
    media_type: &str,
    item: &JellyfinItem,
) -> Result<Option<i64>> {
    let Some(rating) = item.community_rating else {
        return Ok(None);
    };
    let id = cache.next_rating;
    cache.next_rating += 1;
    let mut stmt = tx.prepare_cached(
        "INSERT INTO rating (rating_id, media_id, media_type, rating_type, rating, votes) VALUES (?1,?2,?3,'default',?4,?5)",
    )?;
    stmt.execute(params![
        id,
        media_id,
        media_type,
        rating,
        item.vote_count.unwrap_or(0)
    ])?;
    Ok(Some(id))
}

fn normalize_imdb(raw: &str) -> String {
    crate::jellyfin::types::normalize_imdb_id(raw)
}

fn remember_show_title(cache: &mut FkCache, title_key: &str, show_id: i64) {
    if title_key.is_empty() {
        return;
    }
    let ids = cache
        .shows_by_title
        .entry(title_key.to_string())
        .or_default();
    if !ids.contains(&show_id) {
        ids.push(show_id);
    }
}

fn item_show_year(item: &JellyfinItem) -> Option<i32> {
    item.year
        .filter(|year| *year > 0)
        .or_else(|| item.premiered.as_deref().and_then(year_from_premiered))
}

fn year_from_premiered(premiered: &str) -> Option<i32> {
    let digits: String = premiered
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.len() == 4 {
        digits.parse().ok()
    } else {
        None
    }
}

fn show_identity_conflicts(cache: &FkCache, show_id: i64, item: &JellyfinItem) -> bool {
    let Some(existing) = cache.show_identity.get(&show_id) else {
        return false;
    };
    if let (Some(existing_year), Some(incoming_year)) = (existing.year, item_show_year(item))
        && existing_year != incoming_year
    {
        return true;
    }
    for (kind, value) in provider_pairs(item) {
        if existing
            .providers
            .iter()
            .any(|(existing_kind, existing_value)| {
                existing_kind == &kind && existing_value != &value
            })
        {
            return true;
        }
    }
    false
}

fn remember_show_identity(cache: &mut FkCache, show_id: i64, item: &JellyfinItem) {
    let ident = cache.show_identity.entry(show_id).or_default();
    if ident.year.is_none() {
        ident.year = item_show_year(item);
    }
    for pair in provider_pairs(item) {
        if !ident.providers.iter().any(|(kind, _)| kind == &pair.0) {
            ident.providers.push(pair);
        }
    }
}

fn provider_pairs(item: &JellyfinItem) -> Vec<(String, String)> {
    let Some(obj) = item.provider_ids.as_ref().and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (key, value) in obj {
        let Some(text) = value.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let kind = key.to_ascii_lowercase();
        let text = if kind == "imdb" {
            normalize_imdb(text)
        } else {
            text.to_string()
        };
        if text.is_empty() {
            continue;
        }
        out.push((kind, text));
    }
    out
}

fn default_provider_index(pairs: &[(String, String)]) -> Option<usize> {
    for key in ["imdb", "tvdb", "tmdb"] {
        if let Some(idx) = pairs.iter().position(|(k, _)| k == key) {
            return Some(idx);
        }
    }
    if pairs.is_empty() { None } else { Some(0) }
}

fn episode_guide_json(pairs: &[(String, String)]) -> String {
    let mut map = serde_json::Map::new();
    for (kind, value) in pairs {
        map.insert(kind.clone(), serde_json::Value::String(value.clone()));
    }
    serde_json::Value::Object(map).to_string()
}

/// Kodi `CDateTime::SetFromDBDateTime` wants `YYYY-MM-DD HH:MM:SS`.
pub fn kodi_datetime(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() == 10 && trimmed.as_bytes().get(4) == Some(&b'-') {
        return format!("{trimmed} 00:00:00");
    }
    if trimmed.len() >= 19 {
        let head = if trimmed.is_char_boundary(19) {
            trimmed[..19].to_string()
        } else {
            trimmed.chars().take(19).collect()
        };
        return head.replace('T', " ");
    }
    trimmed.to_string()
}

fn item_date_added(item: &JellyfinItem) -> String {
    item.date_created
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(item.premiered.as_deref())
        .map(kodi_datetime)
        .unwrap_or_default()
}

fn insert_uniqueid_pairs(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    media_id: i64,
    media_type: &str,
    pairs: &[(String, String)],
) -> Result<Option<i64>> {
    tx.execute(
        "DELETE FROM uniqueid WHERE media_id=?1 AND media_type=?2",
        params![media_id, media_type],
    )?;
    let Some(default_idx) = default_provider_index(pairs) else {
        return Ok(None);
    };
    let mut default_id = None;
    for (idx, (kind, value)) in pairs.iter().enumerate() {
        let id = cache.next_uniqueid;
        cache.next_uniqueid += 1;
        tx.execute(
            "INSERT INTO uniqueid (uniqueid_id, media_id, media_type, value, type) VALUES (?1,?2,?3,?4,?5)",
            params![id, media_id, media_type, value, kind],
        )?;
        if idx == default_idx {
            default_id = Some(id);
        }
    }
    Ok(default_id)
}

fn insert_uniqueid(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    media_id: i64,
    media_type: &str,
    item: &JellyfinItem,
) -> Result<Option<i64>> {
    let pairs = provider_pairs(item);
    let id = insert_uniqueid_pairs(tx, cache, media_id, media_type, &pairs)?;
    if media_type == "tvshow" {
        match pairs
            .iter()
            .find(|(k, _)| k == "imdb")
            .map(|(_, v)| v.clone())
        {
            Some(imdb) => {
                cache.show_imdb.insert(media_id, imdb);
            }
            None => {
                cache.show_imdb.remove(&media_id);
            }
        }
    }
    Ok(id)
}

fn episode_provider_pairs(
    cache: &FkCache,
    show_id: i64,
    item: &JellyfinItem,
) -> Vec<(String, String)> {
    let mut pairs = provider_pairs(item);
    if let Some(series_imdb) = cache.show_imdb.get(&show_id) {
        pairs.retain(|(kind, _)| kind != "imdb");
        pairs.insert(0, ("imdb".into(), series_imdb.clone()));
    }
    pairs
}

fn backfill_episode_imdb(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    show_id: i64,
    series_imdb: &str,
) -> Result<()> {
    let episodes: Vec<i64> = {
        let mut stmt = tx.prepare("SELECT idEpisode FROM episode WHERE idShow=?1")?;
        let rows = stmt.query_map(params![show_id], |r| r.get(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for ep_id in episodes {
        tx.execute(
            "DELETE FROM uniqueid WHERE media_id=?1 AND media_type='episode' AND type='imdb'",
            params![ep_id],
        )?;
        let id = cache.next_uniqueid;
        cache.next_uniqueid += 1;
        tx.execute(
            "INSERT INTO uniqueid (uniqueid_id, media_id, media_type, value, type) VALUES (?1,?2,'episode',?3,'imdb')",
            params![id, ep_id, series_imdb],
        )?;
        tx.execute(
            "UPDATE episode SET c20=?1 WHERE idEpisode=?2",
            params![id.to_string(), ep_id],
        )?;
    }
    Ok(())
}

fn insert_art(
    tx: &rusqlite::Transaction<'_>,
    media_id: i64,
    media_type: &str,
    client: &JellyfinClient,
    item: &JellyfinItem,
) -> Result<()> {
    if let Some(tag) = image_tag(item, "Primary") {
        let poster = client.image_url_tagged(&item.id, "Primary", 720, Some(tag));
        write_art(tx, media_id, media_type, "poster", &poster)?;
        write_art(tx, media_id, media_type, "thumb", &poster)?;
    }
    if let Some(tag) = backdrop_tag(item) {
        let fanart = client.image_url_tagged(&item.id, "Backdrop", 1920, Some(tag));
        write_art(tx, media_id, media_type, "fanart", &fanart)?;
    }
    for (img_type, kind) in [
        ("Logo", "clearlogo"),
        ("Banner", "banner"),
        ("Disc", "discart"),
        ("Thumb", "landscape"),
        ("Art", "clearart"),
    ] {
        if let Some(tag) = image_tag(item, img_type) {
            let url = client.image_url_tagged(&item.id, img_type, 800, Some(tag));
            write_art(tx, media_id, media_type, kind, &url)?;
        }
    }
    Ok(())
}

fn write_art(
    tx: &rusqlite::Transaction<'_>,
    media_id: i64,
    media_type: &str,
    kind: &str,
    url: &str,
) -> Result<()> {
    let mut stmt = tx
        .prepare_cached("INSERT INTO art (media_id, media_type, type, url) VALUES (?1,?2,?3,?4)")?;
    stmt.execute(params![media_id, media_type, kind, url])?;
    Ok(())
}

fn image_tag<'a>(item: &'a JellyfinItem, key: &str) -> Option<&'a str> {
    item.image_tags
        .as_ref()
        .and_then(|m| m.get(key))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

fn backdrop_tag(item: &JellyfinItem) -> Option<&str> {
    item.backdrop_image_tags
        .as_ref()
        .and_then(|tags| tags.iter().map(String::as_str).find(|s| !s.is_empty()))
        .or_else(|| image_tag(item, "Backdrop"))
}

fn join_list(values: Option<&[String]>) -> String {
    values.map(|v| v.join(" / ")).unwrap_or_default()
}

fn join_named(values: Option<&[crate::jellyfin::types::Named]>) -> String {
    values
        .map(|v| {
            v.iter()
                .map(|x| x.name.as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        })
        .unwrap_or_default()
}

fn people_named(item: &JellyfinItem, kind: &str) -> String {
    item.people
        .as_ref()
        .map(|people| {
            people
                .iter()
                .filter(|p| p.person_type.as_deref() == Some(kind))
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        })
        .unwrap_or_default()
}

fn trailer_url(item: &JellyfinItem) -> String {
    item.remote_trailers
        .as_ref()
        .and_then(|t| t.first())
        .and_then(|t| t.url.clone())
        .unwrap_or_default()
}

fn remember(cache: &mut FkCache, jellyfin_id: &str, kind: &str, kodi_id: i64, file_id: i64) {
    cache.map_rows.push(MapEntry {
        jellyfin_id: jellyfin_id.to_string(),
        kind: kind.to_string(),
        kodi_id,
        file_id,
    });
}

fn item_sibling_pairs(item: &JellyfinItem) -> Vec<(String, String)> {
    let Some(sources) = item.media_sources.as_deref() else {
        return Vec::new();
    };
    sources
        .iter()
        .filter(|s| !s.id.is_empty() && s.id != item.id)
        .map(|s| (s.id.clone(), item.id.clone()))
        .collect()
}

fn remember_siblings(cache: &mut FkCache, item: &JellyfinItem) {
    cache.sibling_rows.extend(item_sibling_pairs(item));
}

fn actor_id(tx: &rusqlite::Transaction<'_>, cache: &mut FkCache, name: &str) -> Result<i64> {
    if let Some(&id) = cache.actors.get(name) {
        return Ok(id);
    }
    let id = cache.next_actor;
    cache.next_actor += 1;
    let changed = tx.execute(
        "INSERT OR IGNORE INTO actor (actor_id, name) VALUES (?1,?2)",
        params![id, name],
    )?;
    let id = if changed == 0 {
        tx.query_row(
            "SELECT actor_id FROM actor WHERE name=?1",
            params![name],
            |r| r.get(0),
        )?
    } else {
        id
    };
    cache.actors.insert(name.to_string(), id);
    Ok(id)
}

fn link_crew(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    item: &JellyfinItem,
    media_id: i64,
    media_type: &str,
) -> Result<()> {
    let Some(people) = &item.people else {
        return Ok(());
    };
    for person in people {
        let table = match person.person_type.as_deref() {
            Some("Director") => "director_link",
            Some("Writer") => "writer_link",
            _ => continue,
        };
        let id = actor_id(tx, cache, &person.name)?;
        let sql = format!(
            "INSERT OR IGNORE INTO {table} (actor_id, media_id, media_type) VALUES (?1,?2,?3)"
        );
        let mut stmt = tx.prepare_cached(&sql)?;
        stmt.execute(params![id, media_id, media_type])?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn link_names(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    names: &[String],
    table: &str,
    id_col: &str,
    link_table: &str,
    media_id: i64,
    media_type: &str,
) -> Result<()> {
    for raw in names {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        let id = named_id(tx, cache, table, id_col, name)?;
        let sql = format!(
            "INSERT OR IGNORE INTO {link_table} ({id_col}, media_id, media_type) VALUES (?1,?2,?3)"
        );
        let mut stmt = tx.prepare_cached(&sql)?;
        stmt.execute(params![id, media_id, media_type])?;
    }
    Ok(())
}

fn named_id(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    table: &str,
    id_col: &str,
    name: &str,
) -> Result<i64> {
    let existing = match table {
        "genre" => cache.genres.get(name).copied(),
        "tag" => cache.tags.get(name).copied(),
        "country" => cache.countries.get(name).copied(),
        _ => None,
    };
    if let Some(id) = existing {
        return Ok(id);
    }
    let id = match table {
        "genre" => {
            let id = cache.next_genre;
            cache.next_genre += 1;
            id
        }
        "tag" => {
            let id = cache.next_tag;
            cache.next_tag += 1;
            id
        }
        "country" => {
            let id = cache.next_country;
            cache.next_country += 1;
            id
        }
        _ => return Ok(0),
    };
    let sql = format!("INSERT OR IGNORE INTO {table} ({id_col}, name) VALUES (?1,?2)");
    let changed = tx.execute(&sql, params![id, name])?;
    let id = if changed == 0 {
        let lookup = format!("SELECT {id_col} FROM {table} WHERE name=?1");
        tx.query_row(&lookup, params![name], |r| r.get(0))?
    } else {
        id
    };
    match table {
        "genre" => {
            cache.genres.insert(name.to_string(), id);
        }
        "tag" => {
            cache.tags.insert(name.to_string(), id);
        }
        "country" => {
            cache.countries.insert(name.to_string(), id);
        }
        _ => {}
    }
    Ok(id)
}

fn link_named_rows(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    studios: Option<&[crate::jellyfin::types::Named]>,
    media_id: i64,
    media_type: &str,
) -> Result<()> {
    let Some(studios) = studios else {
        return Ok(());
    };
    for studio in studios {
        let name = studio.name.trim();
        if name.is_empty() {
            continue;
        }
        let id = if let Some(&id) = cache.studios.get(name) {
            id
        } else {
            let id = cache.next_studio;
            cache.next_studio += 1;
            let changed = tx.execute(
                "INSERT OR IGNORE INTO studio (studio_id, name) VALUES (?1,?2)",
                params![id, name],
            )?;
            let id = if changed == 0 {
                tx.query_row(
                    "SELECT studio_id FROM studio WHERE name=?1",
                    params![name],
                    |r| r.get(0),
                )?
            } else {
                id
            };
            cache.studios.insert(name.to_string(), id);
            id
        };
        let mut stmt = tx.prepare_cached(
            "INSERT OR IGNORE INTO studio_link (studio_id, media_id, media_type) VALUES (?1,?2,?3)",
        )?;
        stmt.execute(params![id, media_id, media_type])?;
    }
    Ok(())
}

fn clear_links(tx: &rusqlite::Transaction<'_>, media_id: i64, media_type: &str) -> Result<()> {
    for table in [
        "actor_link",
        "director_link",
        "writer_link",
        "genre_link",
        "studio_link",
        "tag_link",
        "country_link",
    ] {
        let sql = format!("DELETE FROM {table} WHERE media_id=?1 AND media_type=?2");
        tx.execute(&sql, params![media_id, media_type])?;
    }
    Ok(())
}

fn link_show_meta(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    item: &JellyfinItem,
    show_id: i64,
    cast_limit: usize,
) -> Result<()> {
    insert_cast(tx, cache, item, show_id, "tvshow", cast_limit)?;
    link_crew(tx, cache, item, show_id, "tvshow")?;
    link_names(
        tx,
        cache,
        item.genres.as_deref().unwrap_or(&[]),
        "genre",
        "genre_id",
        "genre_link",
        show_id,
        "tvshow",
    )?;
    link_named_rows(tx, cache, item.studios.as_deref(), show_id, "tvshow")?;
    link_names(
        tx,
        cache,
        item.tags.as_deref().unwrap_or(&[]),
        "tag",
        "tag_id",
        "tag_link",
        show_id,
        "tvshow",
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn insert_source_file(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    item_id: &str,
    media_id: i64,
    source: &crate::jellyfin::types::MediaSource,
    duration: i64,
    path_id: i64,
    media_type: &str,
    date_added: &str,
) -> Result<()> {
    let file_id = cache.next_file;
    cache.next_file += 1;
    let filename = play_url(item_id, Some(&source.id));
    let mut stmt = tx.prepare_cached(
        "INSERT INTO files (idFile, idPath, strFilename, playCount, lastPlayed, dateAdded) VALUES (?1,?2,?3,0,NULL,?4)",
    )?;
    stmt.execute(params![file_id, path_id, filename, date_added])?;
    let type_id = ensure_version_type(tx, source, cache.caps.video_asset_type_version)?;
    let mut stmt = tx.prepare_cached(
        "INSERT INTO videoversion (idFile, idMedia, media_type, itemType, idType) VALUES (?1,?2,?3,?4,?5)",
    )?;
    stmt.execute(params![
        file_id,
        media_id,
        media_type,
        cache.caps.video_asset_type_version,
        type_id
    ])?;
    if let Some(streams) = source.media_streams.as_ref() {
        insert_streamdetails(tx, file_id, streams, duration)?;
    }
    Ok(())
}

fn insert_alternate_file(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    client: &JellyfinClient,
    item: &JellyfinItem,
    movie_id: i64,
) -> Result<()> {
    let file_id = cache.next_file;
    cache.next_file += 1;
    let filename = format!("plugin://plugin.video.jellykodi/?mode=play&id={}", item.id);
    let (play_count, last_played, pos) = userdata(item);
    let duration = item.runtime_ticks.unwrap_or(0) / 10_000_000;
    let mut stmt = tx.prepare_cached(
        "INSERT INTO files (idFile, idPath, strFilename, playCount, lastPlayed, dateAdded) VALUES (?1,?2,?3,?4,?5,?6)",
    )?;
    stmt.execute(params![
        file_id,
        cache.movie_path_id,
        filename,
        play_count,
        last_played,
        item_date_added(item)
    ])?;
    let type_id = if let Some(sources) = &item.media_sources
        && let Some(first) = sources.first()
    {
        ensure_version_type(tx, first, cache.caps.video_asset_type_version)?
    } else {
        ensure_custom_version_type(tx, &item.name, cache.caps.video_asset_type_version)?
    };
    let mut stmt = tx.prepare_cached(
        "INSERT INTO videoversion (idFile, idMedia, media_type, itemType, idType) VALUES (?1,?2,'movie',?3,?4)",
    )?;
    stmt.execute(params![
        file_id,
        movie_id,
        cache.caps.video_asset_type_version,
        type_id
    ])?;
    if let Some(ref streams) = item.media_streams {
        insert_streamdetails(tx, file_id, streams, duration)?;
    }
    if pos > 0 && duration > 0 {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO bookmark (idFile, timeInSeconds, totalTimeInSeconds, player, type) VALUES (?1,?2,?3,'VideoPlayer',1)",
        )?;
        stmt.execute(params![file_id, pos as f64, duration as f64])?;
    }
    let _ = client;
    remember(cache, &item.id, "movieversion", movie_id, file_id);
    Ok(())
}

pub fn set_movie_collections(conn: &mut Connection, links: &[(i64, i64)]) -> Result<()> {
    if links.is_empty() {
        return Ok(());
    }
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare("UPDATE movie SET idSet=?1 WHERE idMovie=?2")?;
        for &(movie_id, set_id) in links {
            stmt.execute(params![set_id, movie_id])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn insert_cast(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    item: &JellyfinItem,
    media_id: i64,
    media_type: &str,
    cast_limit: usize,
) -> Result<()> {
    let Some(people) = &item.people else {
        return Ok(());
    };
    for (idx, person) in people
        .iter()
        .filter(|p| p.person_type.as_deref() == Some("Actor"))
        .take(cast_limit)
        .enumerate()
    {
        let actor_id = if let Some(&id) = cache.actors.get(&person.name) {
            id
        } else {
            let id = cache.next_actor;
            cache.next_actor += 1;
            let changed = tx.execute(
                "INSERT OR IGNORE INTO actor (actor_id, name) VALUES (?1,?2)",
                params![id, &person.name],
            )?;
            let id = if changed == 0 {
                tx.query_row(
                    "SELECT actor_id FROM actor WHERE name=?1",
                    params![&person.name],
                    |r| r.get(0),
                )?
            } else {
                id
            };
            cache.actors.insert(person.name.clone(), id);
            id
        };
        let mut stmt = tx.prepare_cached(
            "INSERT OR IGNORE INTO actor_link (actor_id, media_id, media_type, role, cast_order) VALUES (?1,?2,?3,?4,?5)",
        )?;
        stmt.execute(params![
            actor_id,
            media_id,
            media_type,
            person.role.as_deref().unwrap_or(""),
            idx as i64
        ])?;
    }
    Ok(())
}

fn insert_streamdetails(
    tx: &rusqlite::Transaction<'_>,
    file_id: i64,
    streams: &[crate::jellyfin::types::MediaStream],
    duration: i64,
) -> Result<()> {
    for s in streams {
        match s.stream_type.as_str() {
            "Video" => {
                let codec = s.normalized_video_codec();
                let aspect = s.parsed_aspect_ratio();
                let width = s.width.unwrap_or(0);
                let height = s.height.unwrap_or(0);
                let hdr = s.hdr_type();
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO streamdetails (idFile, iStreamType, strVideoCodec, fVideoAspect, iVideoWidth, iVideoHeight, iVideoDuration, strStereoMode, strHdrType) VALUES (?1, 0, ?2, ?3, ?4, ?5, ?6, '', ?7)",
                )?;
                stmt.execute(params![
                    file_id, codec, aspect, width, height, duration, hdr
                ])?;
            }
            "Audio" => {
                let codec = s.normalized_audio_codec();
                let channels = s.channels.unwrap_or(2);
                let lang = s.language.as_deref().unwrap_or("");
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO streamdetails (idFile, iStreamType, strAudioCodec, iAudioChannels, strAudioLanguage) VALUES (?1, 1, ?2, ?3, ?4)",
                )?;
                stmt.execute(params![file_id, codec, channels, lang])?;
            }
            "Subtitle" => {
                let lang = s.language.as_deref().unwrap_or("");
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO streamdetails (idFile, iStreamType, strSubtitleLanguage) VALUES (?1, 2, ?2)",
                )?;
                stmt.execute(params![file_id, lang])?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn userdata(item: &JellyfinItem) -> (Option<i32>, Option<String>, i64) {
    match &item.user_data {
        Some(ud) => (
            if ud.played {
                ud.play_count.or(Some(1))
            } else {
                None
            },
            ud.last_played
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(kodi_datetime),
            ud.position_ticks.unwrap_or(0) / 10_000_000,
        ),
        None => (None, None, 0),
    }
}

/// Preserve the target Kodi schema version row (e.g. MyVideos131/149/150/154) on `staging` before
/// copying into an existing live target DB.
fn sync_target_version_row(staging: &Path, target: &Path) -> Result<()> {
    let dst = Connection::open_with_flags(target, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    dst.busy_timeout(std::time::Duration::from_secs(15))?;
    let row: std::result::Result<(i64, i64), rusqlite::Error> = dst.query_row(
        "SELECT idVersion, iCompressCount FROM version LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    );
    let (ver, comp) = match row {
        Ok(pair) => pair,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(()),
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg))) if msg.contains("no such table") => {
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    if ver <= 0 {
        return Ok(());
    }
    let mut src = Connection::open(staging)?;
    let tx = src.transaction()?;
    tx.execute("DELETE FROM version", [])?;
    tx.execute(
        "INSERT INTO version (idVersion, iCompressCount) VALUES (?1, ?2)",
        params![ver, comp],
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
thread_local! {
    static FAIL_SQLITE_BACKUP: std::cell::RefCell<bool> = const { std::cell::RefCell::new(false) };
}

/// Copy `src_path` into `dst_path` via SQLite Online Backup with a hard wall-clock deadline.
fn backup_sqlite(src_path: &Path, dst_path: &Path, timeout: std::time::Duration) -> Result<()> {
    #[cfg(test)]
    if FAIL_SQLITE_BACKUP.with(|slot| *slot.borrow()) {
        return Err(crate::error::JellyError::Deferred(
            "injected sqlite backup failure".into(),
        ));
    }
    use rusqlite::backup::{Backup, StepResult};
    let deadline = std::time::Instant::now() + timeout;
    let src = Connection::open_with_flags(src_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    src.busy_timeout(std::time::Duration::from_secs(5))?;
    let mut dst = Connection::open(dst_path)?;
    dst.busy_timeout(std::time::Duration::from_secs(5))?;
    let backup = Backup::new(&src, &mut dst)?;
    loop {
        match backup.step(500)? {
            StepResult::Done => return Ok(()),
            StepResult::More => {
                if std::time::Instant::now() >= deadline {
                    return Err(crate::error::JellyError::Deferred(format!(
                        "sqlite backup timed out after {}s",
                        timeout.as_secs()
                    )));
                }
            }
            StepResult::Busy | StepResult::Locked => {
                if std::time::Instant::now() >= deadline {
                    return Err(crate::error::JellyError::Deferred(format!(
                        "sqlite backup lock timeout after {}s",
                        timeout.as_secs()
                    )));
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            other => {
                return Err(crate::error::JellyError::Other(format!(
                    "unexpected sqlite backup step result: {other:?}"
                )));
            }
        }
    }
}

/// Snapshot `target` through SQLite into a fresh temp file and atomically replace `bak`
/// so any old `.bak` inode still held open by Kodi is never truncated in place.
fn snapshot_to_backup(target: &Path, bak: &Path) -> Result<()> {
    let parent = bak.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(
        ".{}.tmp.{}",
        bak.file_name().and_then(|n| n.to_str()).unwrap_or("jellykodi.bak"),
        uuid::Uuid::new_v4().simple()
    ));
    let _ = std::fs::remove_file(&tmp);
    if let Err(e) = backup_sqlite(target, &tmp, std::time::Duration::from_secs(15)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::File::open(&tmp).and_then(|f| f.sync_all()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&tmp, bak) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Some(parent) = bak.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// Copy `src` into a temp file beside `dst`, fsync it, then atomically rename over `dst`.
/// The live destination path is never absent and is untouched if the copy or rename fails.
fn copy_replace_atomic(src: &Path, dst: &Path) -> Result<()> {
    let parent = dst.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.tmp.{}",
        dst.file_name().and_then(|n| n.to_str()).unwrap_or("jellykodi.tmp"),
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| -> Result<()> {
        std::fs::copy(src, &tmp)?;
        std::fs::File::open(&tmp)?.sync_all()?;
        std::fs::rename(&tmp, dst)?;
        if let Err(e) = super::sync_parent_dir(dst) {
            return Err(JellyError::RecoveryPending(format!(
                "replaced {} but parent directory sync failed ({e}); recovery pending",
                dst.display()
            )));
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn remove_db_sidecars(path: &Path) {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(sidecar);
    }
}

/// True when any process (Kodi, the daemon, or a test) currently holds the
/// database file open. Replacing or unlinking SQLite sidecars is only safe when
/// no connection can still be using them.
pub fn database_has_open_handles(target: &Path) -> bool {
    let Ok(canonical) = std::fs::canonicalize(target) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().filter(|s| s.chars().all(|c| c.is_ascii_digit())) else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(link) = std::fs::read_link(fd.path())
                && link == canonical
            {
                return true;
            }
        }
    }
    false
}

/// True when a Kodi process is present (or process visibility is unavailable),
/// meaning it could reopen the live database path at any point during replacement.
pub fn kodi_process_running() -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().filter(|s| s.chars().all(|c| c.is_ascii_digit())) else {
            continue;
        };
        let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) else {
            continue;
        };
        if comm.trim().to_ascii_lowercase().starts_with("kodi") {
            return true;
        }
    }
    false
}

/// None when file replacement is safe right now; otherwise a human-readable
/// deferral reason. A point-in-time open-handle scan is only used in addition
/// to requiring Kodi itself to be absent, never as permission to replace a live
/// database while Kodi can still reopen it.
pub fn database_replacement_deferred_reason(target: &Path) -> Option<String> {
    if !target.try_exists().unwrap_or(false) {
        return None;
    }
    if kodi_process_running() || database_has_open_handles(target) {
        return Some(format!(
            "live database {} is busy with open connections or Kodi is running; defer file replacement until Kodi is stopped",
            target.display()
        ));
    }
    None
}

/// Lightweight probe for whether the live database currently rejects a write
/// transaction (for example another connection holds a write lock). Used to
/// gate retries of the in-place SQLite online-backup path without requiring
/// Kodi to exit; file replacement still uses
/// [`database_replacement_deferred_reason`].
pub fn database_write_busy_reason(target: &Path) -> Option<String> {
    if !target.try_exists().unwrap_or(false) {
        return None;
    }
    let conn = match Connection::open(target) {
        Ok(conn) => conn,
        Err(_) => return None,
    };
    let _ = conn.busy_timeout(std::time::Duration::from_millis(250));
    match conn.execute_batch("BEGIN IMMEDIATE; ROLLBACK;") {
        Ok(()) => None,
        Err(rusqlite::Error::SqliteFailure(err, _))
            if matches!(
                err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            Some(format!(
                "live database {} is still write-locked; defer publication retry",
                target.display()
            ))
        }
        Err(_) => None,
    }
}

fn ensure_database_quiesced(target: &Path) -> Result<()> {
    if let Some(reason) = database_replacement_deferred_reason(target) {
        return Err(JellyError::Deferred(reason));
    }
    Ok(())
}

fn sync_file_and_parent(path: &Path) -> Result<()> {
    std::fs::File::open(path)?.sync_all()?;
    super::sync_parent_dir(path)
}

fn replace_live_file(staging: &Path, target: &Path) -> Result<()> {
    ensure_database_quiesced(target)?;
    match std::fs::rename(staging, target) {
        Ok(()) => {}
        Err(rename_err) => copy_replace_atomic(staging, target).map_err(|copy_err| {
            match copy_err {
                e @ JellyError::RecoveryPending(_) => e,
                other => JellyError::Other(format!(
                    "atomic rename into {} failed ({rename_err}); temp copy failed ({other})",
                    target.display()
                )),
            }
        })?,
    }
    if let Err(e) = sync_file_and_parent(target) {
        return Err(JellyError::RecoveryPending(format!(
            "database {} replaced but durability sync failed ({e}); recovery pending",
            target.display()
        )));
    }
    Ok(())
}

/// Safely remove a live database installed at a previously absent path.
/// Clear media rows in place through one transaction so rollback can finish
/// while Kodi holds an open handle to a first-time-installed database.
pub fn clear_video_database_rows(target: &Path) -> Result<()> {
    let conn = Connection::open(target)?;
    conn.busy_timeout(std::time::Duration::from_secs(8))?;
    conn.execute_batch("PRAGMA foreign_keys=OFF;")?;
    let tx = conn.unchecked_transaction()?;
    for table in [
        "actor_link",
        "director_link",
        "writer_link",
        "genre_link",
        "studio_link",
        "tag_link",
        "country_link",
        "bookmark",
        "streamdetails",
        "videoversion",
        "art",
        "rating",
        "uniqueid",
        "movie",
        "episode",
        "seasons",
        "tvshow",
        "sets",
        "files",
        "tvshowlinkpath",
        "actor",
        "studio",
        "genre",
        "tag",
        "country",
    ] {
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            params![table],
            |row| row.get(0),
        )?;
        if exists > 0 {
            tx.execute(&format!("DELETE FROM \"{table}\""), [])?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub fn remove_database_file(target: &Path) -> Result<()> {
    if target.try_exists()? {
        ensure_database_quiesced(target)?;
        std::fs::remove_file(target)?;
    }
    remove_db_sidecars(target);
    super::sync_parent_dir(target)
}

/// Create the pre-swap recovery snapshot before any live file is touched.
/// Returns false when the target did not exist (no snapshot needed/created).
pub fn prepare_swap_backup(target: &Path, backup: &Path) -> Result<bool> {
    if !target.try_exists()? {
        return Ok(false);
    }
    snapshot_to_backup(target, backup)?;
    Ok(true)
}

/// Path for the pre-swap recovery snapshot. Address edits share the normal
/// `.jellykodi.bak`; an identity-switch rebuild uses a distinct path so an older
/// user recovery point in `.jellykodi.bak` is preserved.
pub fn swap_backup_path(target: &Path, identity_switch: bool) -> PathBuf {
    if identity_switch {
        target.with_extension("db.jellykodi.identity.bak")
    } else {
        target.with_extension("db.jellykodi.bak")
    }
}

fn validate_sqlite_snapshot(path: &Path) -> Result<()> {
    if std::fs::metadata(path)?.len() == 0 {
        return Err(JellyError::Other(format!(
            "recovery snapshot {} is empty",
            path.display()
        )));
    }
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let check: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    if check != "ok" {
        return Err(JellyError::Other(format!(
            "recovery snapshot {} failed integrity check: {check}",
            path.display()
        )));
    }
    Ok(())
}

/// Restore `target` from a pre-swap recovery snapshot. Prefers the online backup
/// API so an open Kodi reader sees the old data in place; the atomic file-copy
/// fallback only runs once all open connections have closed.
pub fn restore_from_backup(backup: &Path, target: &Path) -> Result<()> {
    validate_sqlite_snapshot(backup)?;
    if backup_sqlite(backup, target, std::time::Duration::from_secs(15)).is_ok() {
        let _ = checkpoint_target(target);
        return Ok(());
    }
    ensure_database_quiesced(target)?;
    copy_replace_atomic(backup, target)?;
    remove_db_sidecars(target);
    Ok(())
}

/// Parameters for building a staged replacement map database.
pub struct MapRebuildPlan<'a> {
    pub publication_id: &'a str,
    pub count: u64,
    pub rows: &'a [MapEntry],
    pub siblings: &'a [(String, String)],
    pub sibling_map_complete: bool,
    pub delta_boundary: &'a str,
    pub identity: Option<&'a LibraryIdentity>,
}

/// Build a complete replacement map database at `staging` (in the same directory
/// as `live` so it can be published with one atomic rename), seeded from the live
/// map when present. Any failure leaves the live map untouched.
pub fn stage_map_rebuild(live: &Path, staging: &Path, plan: &MapRebuildPlan<'_>) -> Result<()> {
    let parent = staging
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let _ = std::fs::remove_file(staging);
    remove_db_sidecars(staging);
    if live.try_exists()? {
        backup_sqlite(live, staging, std::time::Duration::from_secs(15))?;
    }
    MapDb::rebuild_and_finalize_inner(
        staging,
        plan.count,
        plan.rows,
        plan.siblings,
        plan.sibling_map_complete,
        plan.delta_boundary,
        plan.identity,
    )?;
    MapDb::set_meta(staging, "publication_id", plan.publication_id)?;
    {
        let conn = Connection::open(staging)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")?;
    }
    remove_db_sidecars(staging);
    std::fs::File::open(staging)?.sync_all()?;
    Ok(())
}

fn map_swap_lock_path(map_path: &Path) -> PathBuf {
    let file_name = map_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("jellykodi_map.db");
    map_path.with_file_name(format!("{file_name}.swap.lock"))
}

/// Shared guard held by map readers (such as the IPC stop path) so they never
/// open the live map across a publication rename.
pub fn acquire_map_read_guard(map_path: &Path) -> Result<std::fs::File> {
    let lock_path = map_swap_lock_path(map_path);
    if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    file.lock_shared()?;
    Ok(file)
}

pub fn try_acquire_map_read_guard(map_path: &Path) -> Result<Option<std::fs::File>> {
    let lock_path = map_swap_lock_path(map_path);
    if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    match file.try_lock_shared() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

pub(crate) fn acquire_map_swap_lock(map_path: &Path) -> Result<std::fs::File> {
    let lock_path = map_swap_lock_path(map_path);
    if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    file.lock()?;
    Ok(file)
}

fn checkpoint_map_for_publication(target: &Path) -> Result<()> {
    if !target.try_exists()? {
        return Ok(());
    }
    let conn = Connection::open(target)?;
    conn.busy_timeout(std::time::Duration::from_secs(1))?;
    let (busy, _log, _checkpointed): (i64, i64, i64) = conn.query_row(
        "PRAGMA wal_checkpoint(TRUNCATE)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if busy != 0 {
        return Err(JellyError::Deferred(format!(
            "map database {} WAL checkpoint is busy; deferring publication",
            target.display()
        )));
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedEndpointSessionBindings {
    server_id: String,
    sessions: Vec<String>,
}

fn merge_live_endpoint_session_bindings(target: &Path, staging: &Path) -> Result<Option<String>> {
    let live_raw = match MapDb::get_meta_strict(target, "endpoint_session_bindings")? {
        Some(raw) if !raw.is_empty() && raw != "0" => raw,
        _ => return Ok(None),
    };
    let live: PersistedEndpointSessionBindings =
        match serde_json::from_str::<PersistedEndpointSessionBindings>(&live_raw) {
            Ok(parsed) if !parsed.server_id.is_empty() && !parsed.sessions.is_empty() => parsed,
            _ => return Ok(None),
        };
    let staging_server_id = match MapDb::library_identity(staging)? {
        Some(identity) => identity.server_id,
        None => return Ok(None),
    };
    if live.server_id != staging_server_id {
        return Ok(None);
    }
    let mut merged = match MapDb::get_meta_strict(staging, "endpoint_session_bindings")?
        .filter(|raw| !raw.is_empty() && raw != "0")
        .and_then(|raw| serde_json::from_str::<PersistedEndpointSessionBindings>(&raw).ok())
    {
        Some(existing) if existing.server_id == staging_server_id => existing,
        _ => PersistedEndpointSessionBindings {
            server_id: staging_server_id,
            sessions: Vec::new(),
        },
    };
    let mut changed = false;
    for session_id in live.sessions {
        if !session_id.is_empty() && !merged.sessions.iter().any(|s| s == &session_id) {
            merged.sessions.push(session_id);
            changed = true;
        }
    }
    if !changed {
        return Ok(None);
    }
    if merged.sessions.len() > 64 {
        let excess = merged.sessions.len() - 64;
        merged.sessions.drain(0..excess);
    }
    let encoded = serde_json::to_string(&merged)
        .map_err(|e| JellyError::Other(format!("serialize endpoint session bindings: {e}")))?;
    Ok(Some(encoded))
}

pub(super) fn publish_staged_file_locked(staging: &Path, target: &Path) -> Result<()> {
    // Flush committed WAL frames into the live map before deleting sidecars so
    // a failed rename cannot discard them.
    checkpoint_map_for_publication(target)?;
    let mut staging_dirty = false;
    let pending_force_rebuild =
        MapDb::get_meta_strict(target, "force_rebuild")?
            .filter(|value| !value.is_empty() && value != "0");
    if let Some(token) = pending_force_rebuild {
        // Write the request into the staged map before the atomic rename so a
        // crash or failed write can never drop it between rename steps.
        MapDb::set_meta(staging, "force_rebuild", &token)?;
        staging_dirty = true;
    }
    if let Some(merged_bindings) = merge_live_endpoint_session_bindings(target, staging)? {
        MapDb::set_meta(staging, "endpoint_session_bindings", &merged_bindings)?;
        staging_dirty = true;
    }
    if staging_dirty {
        let conn = Connection::open(staging)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")?;
        drop(conn);
        remove_db_sidecars(staging);
        std::fs::File::open(staging)?.sync_all()?;
    }
    // Remove stale sidecars before the rename so old WAL frames can never be
    // associated with the newly installed map file.
    remove_db_sidecars(target);
    std::fs::rename(staging, target)?;
    remove_db_sidecars(target);
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty())
        && let Ok(dir) = std::fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Publish a staged replacement file over `target` with one atomic rename.
/// The previous file remains at `target` if the rename fails.
pub fn publish_staged_file(staging: &Path, target: &Path) -> Result<()> {
    let _map_swap = acquire_map_swap_lock(target)?;
    publish_staged_file_locked(staging, target)
}

/// Flush the target's write-ahead log so an in-place backup is not blocked by stale frames.
fn checkpoint_target(target: &Path) -> Result<()> {
    let conn = rusqlite::Connection::open(target)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    Ok(())
}

/// Failure from [`swap_into_place`], tagged with whether the live target may
/// already have been replaced or moved, or whether replacement was deferred
/// because another process still holds the database open.
#[derive(Debug)]
pub enum SwapError {
    Refused(JellyError),
    NeedsRestart(JellyError),
    Deferred(JellyError),
}

impl SwapError {
    pub fn needs_restart(&self) -> bool {
        matches!(self, Self::NeedsRestart(_))
    }
}

impl From<SwapError> for JellyError {
    fn from(err: SwapError) -> Self {
        match err {
            SwapError::Refused(e) | SwapError::NeedsRestart(e) | SwapError::Deferred(e) => e,
        }
    }
}

/// Outcome of installing a staged database over the live target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwapOutcome {
    pub live_updated: bool,
    pub target_existed: bool,
    pub backup_created: bool,
}

/// Replace `target` with `staging`.
///
/// When `target` already exists, copies pages into the existing inode via SQLite's
/// Online Backup API so a running Kodi process sees the new data immediately without
/// keeping a stale file descriptor on `.bak`. Returns `Ok(true)` when updated live
/// (or freshly created), or `Ok(false)` when it fell back to a file rename (Kodi
/// needs a restart to reopen the new inode).
pub fn swap_into_place(staging: &Path, target: &Path) -> std::result::Result<bool, SwapError> {
    swap_into_place_with_backup(staging, target, None)
}

/// Like [`swap_into_place`], but writes the pre-swap recovery snapshot to `backup`
/// when supplied (defaults to `.jellykodi.bak`).
pub fn swap_into_place_with_backup(
    staging: &Path,
    target: &Path,
    backup: Option<&Path>,
) -> std::result::Result<bool, SwapError> {
    let bak = backup
        .map(Path::to_path_buf)
        .unwrap_or_else(|| swap_backup_path(target, false));
    swap_into_place_with_snapshot(staging, target, &bak, false).map(|o| o.live_updated)
}

/// Install `staging` over `target` and report whether a snapshot was created for
/// this swap (or whether the target was originally absent). `backup_already_created`
/// lets a caller create the snapshot before writing a publication journal.
pub fn swap_into_place_with_snapshot(
    staging: &Path,
    target: &Path,
    backup: &Path,
    backup_already_created: bool,
) -> std::result::Result<SwapOutcome, SwapError> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| SwapError::Refused(e.into()))?;
    }
    if target.exists() {
        sync_target_version_row(staging, target).map_err(SwapError::Refused)?;
        // Flush pending WAL frames so the in-place copy is less likely to hit a busy lock.
        if let Err(e) = checkpoint_target(target) {
            tracing::debug!("pre-swap wal checkpoint skipped ({e})");
        }
        if !backup_already_created {
            snapshot_to_backup(target, backup).map_err(|e| {
                tracing::warn!(
                    "recovery backup of {} to {} failed ({e}); aborting swap",
                    target.display(),
                    backup.display()
                );
                SwapError::Refused(e)
            })?;
        }
        let mut attempt = 0u32;
        let backup_result = loop {
            attempt += 1;
            match backup_sqlite(staging, target, std::time::Duration::from_secs(20)) {
                Ok(()) => break Ok(()),
                Err(e) if attempt < 2 => {
                    tracing::warn!(
                        attempt,
                        "in-place sqlite backup into {} failed ({e}); retrying after checkpoint",
                        target.display()
                    );
                    let _ = checkpoint_target(target);
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
                Err(e) => break Err(e),
            }
        };
        match backup_result {
            Ok(()) => {
                if let Err(fsync_err) = sync_file_and_parent(target) {
                    tracing::warn!(
                        "live database {} updated but durability sync failed ({fsync_err}); recovery pending",
                        target.display()
                    );
                    return Err(SwapError::Refused(JellyError::RecoveryPending(format!(
                        "live database {} updated but durability sync failed ({fsync_err}); recovery pending",
                        target.display()
                    ))));
                }
                let _ = std::fs::remove_file(staging);
                return Ok(SwapOutcome {
                    live_updated: true,
                    target_existed: true,
                    backup_created: true,
                });
            }
            Err(e) => {
                tracing::warn!(
                    "in-place sqlite backup into {} failed ({e}); deferring file replacement until the live database is quiesced",
                    target.display()
                );
                // A file replacement while Kodi still holds the old database
                // open would leave old and new connections racing on the same
                // journal paths. Defer it instead of replacing/moving in place.
                ensure_database_quiesced(target).map_err(SwapError::Deferred)?;
                match replace_live_file(staging, target) {
                    Ok(()) => {}
                    Err(JellyError::Deferred(message)) => {
                        return Err(SwapError::Deferred(JellyError::Deferred(message)));
                    }
                    Err(install_err) => return Err(SwapError::Refused(install_err)),
                }
                let _ = std::fs::remove_file(staging);
                remove_db_sidecars(target);
                if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty())
                    && let Err(fsync_err) = std::fs::File::open(parent).and_then(|f| f.sync_all())
                {
                    tracing::warn!(
                        "parent dir fsync after rename swap into {} failed ({fsync_err})",
                        target.display()
                    );
                }
                return Ok(SwapOutcome {
                    live_updated: false,
                    target_existed: true,
                    backup_created: true,
                });
            }
        }
    }
    replace_live_file(staging, target).map_err(|e| match e {
        JellyError::Deferred(message) => SwapError::Deferred(JellyError::Deferred(message)),
        other => SwapError::Refused(other),
    })?;
    let _ = std::fs::remove_file(staging);
    remove_db_sidecars(target);
    Ok(SwapOutcome {
        live_updated: true,
        target_existed: false,
        backup_created: false,
    })
}

#[derive(Debug, Clone)]
pub struct MappedRow {
    pub kind: String,
    pub kodi_id: i64,
    pub file_id: i64,
}

#[derive(Debug, Clone)]
pub struct LocalHit {
    pub jellyfin_id: String,
    pub kind: String,
    pub title: String,
    pub year: i32,
    pub plot: String,
    pub rating: f64,
    pub votes: i32,
    pub art: FxHashMap<String, String>,
}

fn open_map_db(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(8))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    Ok(conn)
}

pub fn hydrate_parents(cache: &mut FkCache, map_path: &Path) -> Result<()> {
    if !map_path.exists() {
        return Ok(());
    }
    let conn = open_map_db(map_path)?;
    let mut stmt = conn.prepare(
        "SELECT jellyfin_id, kind, kodi_id FROM map WHERE kind IN ('movie','tvshow','season')",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (id, kind, kodi_id) = row?;
        match kind.as_str() {
            "movie" => {
                cache.movies.insert(id, kodi_id);
            }
            "tvshow" => {
                cache.shows.insert(id, kodi_id);
            }
            "season" => {
                cache.seasons.insert(id, kodi_id);
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn insert_live_items(
    videos: &Path,
    map_path: &Path,
    client: &JellyfinClient,
    items: &[JellyfinItem],
    cast_limit: usize,
) -> Result<()> {
    if items.is_empty() || !videos.exists() {
        return Ok(());
    }
    let mut conn = Connection::open(videos)?;
    conn.busy_timeout(std::time::Duration::from_secs(8))?;
    let mut cache = FkCache::resume(&conn)?;
    hydrate_parents(&mut cache, map_path)?;
    bulk_insert_items(&mut conn, &mut cache, client, items, cast_limit)?;
    MapDb::upsert_rows(map_path, &cache.take_map())?;
    MapDb::upsert_siblings(map_path, &cache.take_siblings())?;
    Ok(())
}

fn delete_file_rows(tx: &rusqlite::Transaction<'_>, file_id: i64) -> Result<()> {
    tx.execute("DELETE FROM bookmark WHERE idFile=?1", params![file_id])?;
    tx.execute("DELETE FROM streamdetails WHERE idFile=?1", params![file_id])?;
    tx.execute("DELETE FROM videoversion WHERE idFile=?1", params![file_id])?;
    tx.execute("DELETE FROM files WHERE idFile=?1", params![file_id])?;
    Ok(())
}

fn collect_version_files(
    tx: &rusqlite::Transaction<'_>,
    media_id: i64,
    media_type: &str,
) -> Result<Vec<i64>> {
    let mut stmt =
        tx.prepare("SELECT idFile FROM videoversion WHERE idMedia=?1 AND media_type=?2")?;
    let rows = stmt.query_map(params![media_id, media_type], |r| r.get::<_, i64>(0))?;
    let out = rows.collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(out)
}

fn delete_episode_row(
    tx: &rusqlite::Transaction<'_>,
    ep_id: i64,
    ep_file_id: i64,
) -> Result<()> {
    let mut file_ids = collect_version_files(tx, ep_id, "episode")?;
    if ep_file_id > 0 && !file_ids.contains(&ep_file_id) {
        file_ids.push(ep_file_id);
    }
    for fid in file_ids {
        delete_file_rows(tx, fid)?;
    }
    tx.execute(
        "DELETE FROM art WHERE media_id=?1 AND media_type='episode'",
        params![ep_id],
    )?;
    tx.execute(
        "DELETE FROM rating WHERE media_id=?1 AND media_type='episode'",
        params![ep_id],
    )?;
    tx.execute(
        "DELETE FROM uniqueid WHERE media_id=?1 AND media_type='episode'",
        params![ep_id],
    )?;
    clear_links(tx, ep_id, "episode")?;
    tx.execute("DELETE FROM episode WHERE idEpisode=?1", params![ep_id])?;
    Ok(())
}

pub fn delete_mapped(videos: &Path, map_path: &Path, jellyfin_id: &str) -> Result<()> {
    let Some(row) = MapDb::lookup(map_path, jellyfin_id)? else {
        return Ok(());
    };
    let shared_show = row.kind == "tvshow"
        && MapDb::has_other_kodi_mapping(map_path, "tvshow", row.kodi_id, jellyfin_id)?;
    let mut child_removals: Vec<(String, i64)> = MapDb::pending_cleanup(map_path, jellyfin_id)?;
    if videos.exists() {
        let mut conn = Connection::open(videos)?;
        conn.busy_timeout(std::time::Duration::from_secs(8))?;
        let tx = conn.transaction()?;
        match row.kind.as_str() {
            "movie" => {
                for fid in collect_version_files(&tx, row.kodi_id, "movie")? {
                    delete_file_rows(&tx, fid)?;
                }
                tx.execute("DELETE FROM movie WHERE idMovie=?1", params![row.kodi_id])?;
            }
            "episode" => {
                for fid in collect_version_files(&tx, row.kodi_id, "episode")? {
                    delete_file_rows(&tx, fid)?;
                }
                tx.execute("DELETE FROM episode WHERE idEpisode=?1", params![row.kodi_id])?;
            }
            "tvshow" => {
                if !shared_show {
                    let episodes: Vec<(i64, i64)> = {
                        let mut stmt =
                            tx.prepare("SELECT idEpisode, COALESCE(idFile, 0) FROM episode WHERE idShow=?1")?;
                        let rows = stmt.query_map(params![row.kodi_id], |r| {
                            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                        })?;
                        rows.collect::<std::result::Result<Vec<_>, _>>()?
                    };
                    for (ep_id, ep_file_id) in episodes {
                        delete_episode_row(&tx, ep_id, ep_file_id)?;
                        child_removals.push(("episode".into(), ep_id));
                    }
                    let seasons: Vec<i64> = {
                        let mut stmt = tx.prepare("SELECT idSeason FROM seasons WHERE idShow=?1")?;
                        let rows = stmt.query_map(params![row.kodi_id], |r| r.get::<_, i64>(0))?;
                        rows.collect::<std::result::Result<Vec<_>, _>>()?
                    };
                    for season_id in seasons {
                        child_removals.push(("season".into(), season_id));
                    }
                    tx.execute("DELETE FROM seasons WHERE idShow=?1", params![row.kodi_id])?;
                    tx.execute("DELETE FROM tvshow WHERE idShow=?1", params![row.kodi_id])?;
                }
            }
            "season" => {
                let episodes: Vec<(i64, i64)> = {
                    let mut stmt =
                        tx.prepare("SELECT idEpisode, COALESCE(idFile, 0) FROM episode WHERE idSeason=?1")?;
                    let rows = stmt.query_map(params![row.kodi_id], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                    })?;
                    rows.collect::<std::result::Result<Vec<_>, _>>()?
                };
                for (ep_id, ep_file_id) in episodes {
                    delete_episode_row(&tx, ep_id, ep_file_id)?;
                    child_removals.push(("episode".into(), ep_id));
                }
                tx.execute("DELETE FROM seasons WHERE idSeason=?1", params![row.kodi_id])?;
            }
            "set" => {
                tx.execute(
                    "UPDATE movie SET idSet = NULL WHERE idSet=?1",
                    params![row.kodi_id],
                )?;
                tx.execute("DELETE FROM sets WHERE idSet=?1", params![row.kodi_id])?;
            }
            _ => {}
        }
        if !shared_show && row.file_id > 0 && file_belongs_to(&tx, row.file_id, jellyfin_id)? {
            delete_file_rows(&tx, row.file_id)?;
        }
        if !child_removals.is_empty() {
            MapDb::record_pending_cleanup(map_path, jellyfin_id, &child_removals)?;
        }
        tx.commit()?;
    }
    MapDb::finish_delete_mapping(map_path, jellyfin_id, &child_removals)?;
    Ok(())
}

/// Update metadata, art, ratings, uniqueids, and link tables for already-mapped items.
/// Reuses a single `FkCache::resume` across the whole batch to avoid repeated library scans.
/// Preserves `files.playCount`, `files.lastPlayed`, `files.dateAdded`, `bookmark`, and `movie.idSet`.
pub fn update_mapped_items(
    videos: &Path,
    map_path: &Path,
    client: &JellyfinClient,
    items: &[JellyfinItem],
    cast_limit: usize,
) -> Result<Vec<(String, crate::error::JellyError)>> {
    if items.is_empty() || !videos.exists() {
        return Ok(Vec::new());
    }
    let mut mapped: Vec<(MappedRow, &JellyfinItem)> = Vec::with_capacity(items.len());
    for item in items {
        if let Some(row) = MapDb::lookup(map_path, &item.id)? {
            mapped.push((row, item));
        }
    }
    if mapped.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = Connection::open(videos)?;
    conn.busy_timeout(std::time::Duration::from_secs(8))?;
    let tx = conn.transaction()?;
    let mut cache = FkCache::resume(&tx)?;
    let mut errors = Vec::new();
    for (row, item) in mapped {
        if let Err(e) = update_mapped_item_with_cache(&tx, &mut cache, client, &row, item, cast_limit)
        {
            errors.push((item.id.clone(), e));
        }
    }
    tx.commit()?;
    Ok(errors)
}

pub fn update_mapped_item(
    videos: &Path,
    map_path: &Path,
    client: &JellyfinClient,
    item: &JellyfinItem,
    cast_limit: usize,
) -> Result<()> {
    let errors = update_mapped_items(videos, map_path, client, std::slice::from_ref(item), cast_limit)?;
    if let Some((_, err)) = errors.into_iter().next() {
        return Err(err);
    }
    Ok(())
}

fn update_mapped_item_with_cache(
    tx: &rusqlite::Transaction<'_>,
    cache: &mut FkCache,
    client: &JellyfinClient,
    row: &MappedRow,
    item: &JellyfinItem,
    cast_limit: usize,
) -> Result<()> {
    let providers_present = item
        .provider_ids
        .as_ref()
        .and_then(|v| v.as_object())
        .is_some_and(|obj| !obj.is_empty());

    match (row.kind.as_str(), item.item_type.as_str()) {
        ("movie", "Movie") => {
            let movie_id = row.kodi_id;
            tx.execute(
                "DELETE FROM rating WHERE media_id=?1 AND media_type='movie'",
                params![movie_id],
            )?;
            let rating_id = insert_rating(tx, cache, movie_id, "movie", item)?;
            let uniqueid_text = if providers_present {
                insert_uniqueid(tx, cache, movie_id, "movie", item)?
                    .map(|id| id.to_string())
                    .unwrap_or_default()
            } else {
                tx.query_row(
                    "SELECT COALESCE(c09, '') FROM movie WHERE idMovie=?1",
                    params![movie_id],
                    |r| r.get::<_, String>(0),
                )?
            };
            let genres = join_list(item.genres.as_deref());
            let studios = join_named(item.studios.as_deref());
            let writers = people_named(item, "Writer");
            let directors = people_named(item, "Director");
            let countries = join_list(item.production_locations.as_deref());
            let trailer = trailer_url(item);
            let sort = item.sort_name.clone().unwrap_or_else(|| item.name.clone());
            let short_plot: String = item
                .overview
                .as_deref()
                .unwrap_or("")
                .chars()
                .take(255)
                .collect();
            let duration = item.runtime_ticks.unwrap_or(0) / 10_000_000;
            if cache.caps.has_movie_premiered {
                tx.execute(
                    "UPDATE movie SET c00=?1, c01=?2, c02=?3, c03=?4, c04=?5, c05=?6, c06=?7, c07=?8, c09=?9, c10=?10, c11=?11, c12=?12, c14=?13, c15=?14, c16=?15, c18=?16, c19=?17, c21=?18, premiered=?19 WHERE idMovie=?20",
                    params![
                        item.name,
                        item.overview.as_deref().unwrap_or(""),
                        short_plot,
                        item.tagline(),
                        item.vote_count.unwrap_or(0).to_string(),
                        rating_id.map(|id| id.to_string()).unwrap_or_default(),
                        writers,
                        item.year.unwrap_or(0).to_string(),
                        uniqueid_text,
                        sort,
                        duration.to_string(),
                        item.mpaa.as_deref().unwrap_or(""),
                        genres,
                        directors,
                        item.display_original_title(),
                        studios,
                        trailer,
                        countries,
                        item.premiered.as_deref().unwrap_or(""),
                        movie_id,
                    ],
                )?;
            } else {
                tx.execute(
                    "UPDATE movie SET c00=?1, c01=?2, c02=?3, c03=?4, c04=?5, c05=?6, c06=?7, c07=?8, c09=?9, c10=?10, c11=?11, c12=?12, c14=?13, c15=?14, c16=?15, c18=?16, c19=?17, c21=?18 WHERE idMovie=?19",
                    params![
                        item.name,
                        item.overview.as_deref().unwrap_or(""),
                        short_plot,
                        item.tagline(),
                        item.vote_count.unwrap_or(0).to_string(),
                        rating_id.map(|id| id.to_string()).unwrap_or_default(),
                        writers,
                        item.year.unwrap_or(0).to_string(),
                        uniqueid_text,
                        sort,
                        duration.to_string(),
                        item.mpaa.as_deref().unwrap_or(""),
                        genres,
                        directors,
                        item.display_original_title(),
                        studios,
                        trailer,
                        countries,
                        movie_id,
                    ],
                )?;
            }
            tx.execute(
                "DELETE FROM art WHERE media_id=?1 AND media_type='movie'",
                params![movie_id],
            )?;
            insert_art(tx, movie_id, "movie", client, item)?;
            clear_links(tx, movie_id, "movie")?;
            cache.tags.clear();
            insert_cast(tx, cache, item, movie_id, "movie", cast_limit)?;
            link_crew(tx, cache, item, movie_id, "movie")?;
            link_names(
                tx,
                cache,
                item.genres.as_deref().unwrap_or(&[]),
                "genre",
                "genre_id",
                "genre_link",
                movie_id,
                "movie",
            )?;
            link_named_rows(tx, cache, item.studios.as_deref(), movie_id, "movie")?;
            link_names(
                tx,
                cache,
                item.tags.as_deref().unwrap_or(&[]),
                "tag",
                "tag_id",
                "tag_link",
                movie_id,
                "movie",
            )?;
            link_names(
                tx,
                cache,
                item.production_locations.as_deref().unwrap_or(&[]),
                "country",
                "country_id",
                "country_link",
                movie_id,
                "movie",
            )?;
        }
        ("tvshow", "Series") => {
            let show_id = row.kodi_id;
            let genres = join_list(item.genres.as_deref());
            let studios = join_named(item.studios.as_deref());
            tx.execute(
                "DELETE FROM rating WHERE media_id=?1 AND media_type='tvshow'",
                params![show_id],
            )?;
            let rating_id = insert_rating(tx, cache, show_id, "tvshow", item)?;
            let (guide, uniqueid_text) = if providers_present {
                let pairs = provider_pairs(item);
                let guide = episode_guide_json(&pairs);
                let uniqueid_id =
                    insert_uniqueid_pairs(tx, cache, show_id, "tvshow", &pairs)?;
                if let Some(imdb) = pairs
                    .iter()
                    .find(|(k, _)| k == "imdb")
                    .map(|(_, v)| v.clone())
                {
                    cache.show_imdb.insert(show_id, imdb.clone());
                    backfill_episode_imdb(tx, cache, show_id, &imdb)?;
                } else {
                    cache.show_imdb.remove(&show_id);
                }
                (
                    guide,
                    uniqueid_id.map(|id| id.to_string()).unwrap_or_default(),
                )
            } else {
                tx.query_row(
                    "SELECT COALESCE(NULLIF(c10, ''), '{}'), COALESCE(c12, '') FROM tvshow WHERE idShow=?1",
                    params![show_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )?
            };
            let original = item.display_original_title();
            let sort = item.sort_name.clone().unwrap_or_else(|| item.name.clone());
            let trailer = trailer_url(item);
            let tagline = item.tagline();
            if cache.caps.has_tvshow_tagline {
                tx.execute(
                    "UPDATE tvshow SET c00=?1, c01=?2, c02=?3, c04=?4, c05=?5, c08=?6, c09=?7, c10=?8, c12=?9, c13=?10, c14=?11, c15=?12, c16=?13, tagLine=?14 WHERE idShow=?15",
                    params![
                        item.name,
                        item.overview.as_deref().unwrap_or(""),
                        item.status.as_deref().unwrap_or(""),
                        rating_id.map(|id| id.to_string()).unwrap_or_default(),
                        item.premiered.as_deref().unwrap_or(""),
                        genres,
                        original,
                        guide,
                        uniqueid_text,
                        item.mpaa.as_deref().unwrap_or(""),
                        studios,
                        sort,
                        trailer,
                        tagline,
                        show_id,
                    ],
                )?;
            } else {
                tx.execute(
                    "UPDATE tvshow SET c00=?1, c01=?2, c02=?3, c04=?4, c05=?5, c08=?6, c09=?7, c10=?8, c12=?9, c13=?10, c14=?11, c15=?12, c16=?13 WHERE idShow=?14",
                    params![
                        item.name,
                        item.overview.as_deref().unwrap_or(""),
                        item.status.as_deref().unwrap_or(""),
                        rating_id.map(|id| id.to_string()).unwrap_or_default(),
                        item.premiered.as_deref().unwrap_or(""),
                        genres,
                        original,
                        guide,
                        uniqueid_text,
                        item.mpaa.as_deref().unwrap_or(""),
                        studios,
                        sort,
                        trailer,
                        show_id,
                    ],
                )?;
            }
            tx.execute(
                "INSERT OR IGNORE INTO tvshowlinkpath (idShow, idPath) VALUES (?1,?2)",
                params![show_id, cache.tv_path_id],
            )?;
            tx.execute(
                "DELETE FROM art WHERE media_id=?1 AND media_type='tvshow'",
                params![show_id],
            )?;
            insert_art(tx, show_id, "tvshow", client, item)?;
            clear_links(tx, show_id, "tvshow")?;
            cache.tags.clear();
            link_show_meta(tx, cache, item, show_id, cast_limit)?;
        }
        ("season", "Season") => {
            let season_id = row.kodi_id;
            let num = item.index_number.or(item.parent_index).unwrap_or(0);
            if cache.caps.has_seasons_plot {
                tx.execute(
                    "UPDATE seasons SET season=?1, name=?2, plot=?3 WHERE idSeason=?4",
                    params![
                        num,
                        item.name,
                        item.overview.as_deref().unwrap_or(""),
                        season_id,
                    ],
                )?;
            } else {
                tx.execute(
                    "UPDATE seasons SET season=?1, name=?2 WHERE idSeason=?3",
                    params![num, item.name, season_id],
                )?;
            }
            tx.execute(
                "DELETE FROM art WHERE media_id=?1 AND media_type='season'",
                params![season_id],
            )?;
            insert_art(tx, season_id, "season", client, item)?;
        }
        ("episode", "Episode") => {
            let ep_id = row.kodi_id;
            let show_id: i64 = tx
                .query_row(
                    "SELECT idShow FROM episode WHERE idEpisode=?1",
                    params![ep_id],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            tx.execute(
                "DELETE FROM rating WHERE media_id=?1 AND media_type='episode'",
                params![ep_id],
            )?;
            let rating_id = insert_rating(tx, cache, ep_id, "episode", item)?;
            let uniqueid_text = if providers_present || cache.show_imdb.contains_key(&show_id) {
                let ep_pairs = episode_provider_pairs(cache, show_id, item);
                insert_uniqueid_pairs(tx, cache, ep_id, "episode", &ep_pairs)?
                    .map(|id| id.to_string())
                    .unwrap_or_default()
            } else {
                tx.query_row(
                    "SELECT COALESCE(c20, '') FROM episode WHERE idEpisode=?1",
                    params![ep_id],
                    |r| r.get::<_, String>(0),
                )?
            };
            let duration = item.runtime_ticks.unwrap_or(0) / 10_000_000;
            let duration_str = if duration > 0 {
                duration.to_string()
            } else {
                String::new()
            };
            tx.execute(
                "UPDATE episode SET c00=?1, c01=?2, c03=?3, c04=?4, c05=?5, c09=?6, c10=?7, c12=?8, c13=?9, c20=?10 WHERE idEpisode=?11",
                params![
                    item.name,
                    item.overview.as_deref().unwrap_or(""),
                    rating_id.map(|id| id.to_string()).unwrap_or_default(),
                    people_named(item, "Writer"),
                    item.premiered.as_deref().unwrap_or(""),
                    duration_str,
                    people_named(item, "Director"),
                    item.parent_index.unwrap_or(0).to_string(),
                    item.index_number.unwrap_or(0).to_string(),
                    uniqueid_text,
                    ep_id,
                ],
            )?;
            tx.execute(
                "DELETE FROM art WHERE media_id=?1 AND media_type='episode'",
                params![ep_id],
            )?;
            insert_art(tx, ep_id, "episode", client, item)?;
            clear_links(tx, ep_id, "episode")?;
            if cast_limit > 0 {
                insert_cast(tx, cache, item, ep_id, "episode", cast_limit)?;
            }
            link_crew(tx, cache, item, ep_id, "episode")?;
        }
        ("set", "BoxSet") => {
            let set_id = row.kodi_id;
            tx.execute(
                "UPDATE sets SET strSet=?1, strOverview=?2 WHERE idSet=?3",
                params![item.name, item.overview.as_deref().unwrap_or(""), set_id],
            )?;
            tx.execute(
                "DELETE FROM art WHERE media_id=?1 AND media_type='set'",
                params![set_id],
            )?;
            insert_art(tx, set_id, "set", client, item)?;
        }
        _ => {}
    }
    Ok(())
}

/// Replace all `movie.idSet` links pointing at `boxset_id` with `movie_ids` in one transaction.
pub fn replace_boxset_membership(
    videos: &Path,
    map_path: &Path,
    boxset_id: &str,
    movie_ids: &[String],
) -> Result<()> {
    let Some(set_row) = MapDb::lookup(map_path, boxset_id)? else {
        return Ok(());
    };
    if set_row.kind != "set" || !videos.exists() {
        return Ok(());
    }
    let map_conn = open_map_db(map_path)?;
    let mut kodi_movie_ids = Vec::new();
    for mid in movie_ids {
        match map_conn.query_row(
            "SELECT kind, kodi_id FROM map WHERE jellyfin_id=?1",
            params![mid],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        ) {
            Ok((kind, kodi_id)) if kind == "movie" => kodi_movie_ids.push(kodi_id),
            Ok(_) | Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(e) => return Err(e.into()),
        }
    }
    drop(map_conn);
    let mut conn = Connection::open(videos)?;
    conn.busy_timeout(std::time::Duration::from_secs(8))?;
    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE movie SET idSet = NULL WHERE idSet = ?1",
        params![set_row.kodi_id],
    )?;
    if !kodi_movie_ids.is_empty() {
        let mut stmt = tx.prepare("UPDATE movie SET idSet = ?1 WHERE idMovie = ?2")?;
        for movie_id in kodi_movie_ids {
            stmt.execute(params![set_row.kodi_id, movie_id])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Replace extra version files and upsert the primary `videoversion` row.
/// Does not delete the primary file, so `delete_videoversion` cannot wipe its stream details.
pub fn refresh_item_versions(videos: &Path, map_path: &Path, item: &JellyfinItem) -> Result<()> {
    let Some(row) = MapDb::lookup(map_path, &item.id)? else {
        return Ok(());
    };
    if !matches!(row.kind.as_str(), "movie" | "episode") || row.file_id <= 0 || !videos.exists() {
        return Ok(());
    }
    let media_type = row.kind.as_str();
    let mut conn = Connection::open(videos)?;
    conn.busy_timeout(std::time::Duration::from_secs(8))?;
    let tx = conn.transaction()?;
    let mut cache = FkCache::init(&tx)?;
    cache.next_file = max_plus(&tx, "SELECT COALESCE(MAX(idFile),0) FROM files")?;
    let sources = item.media_sources.clone().unwrap_or_default();
    let default_source = pick_default_source(&sources);
    let primary = row.file_id;
    let existing: Vec<(i64, String)> = {
        let mut stmt = tx.prepare(
            "SELECT v.idFile, COALESCE(f.strFilename, '') FROM videoversion v
             LEFT JOIN files f ON f.idFile = v.idFile
             WHERE v.idMedia=?1 AND v.media_type=?2 AND v.itemType=?3 AND v.idFile<>?4",
        )?;
        let rows = stmt.query_map(
            params![
                row.kodi_id,
                media_type,
                cache.caps.video_asset_type_version,
                primary
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let type_id = if sources.len() > 1 {
        match default_source {
            Some(source) => ensure_version_type(&tx, source, cache.caps.video_asset_type_version)?,
            None => VIDEO_VERSION_ID_DEFAULT,
        }
    } else {
        VIDEO_VERSION_ID_DEFAULT
    };
    tx.execute(
        "INSERT INTO videoversion (idFile, idMedia, media_type, itemType, idType) VALUES (?1,?2,?3,?4,?5)
         ON CONFLICT(idFile) DO UPDATE SET idMedia=excluded.idMedia, media_type=excluded.media_type, itemType=excluded.itemType, idType=excluded.idType",
        params![
            primary,
            row.kodi_id,
            media_type,
            cache.caps.video_asset_type_version,
            type_id
        ],
    )?;
    tx.execute(
        "DELETE FROM streamdetails WHERE idFile=?1",
        params![primary],
    )?;
    let duration = item.runtime_ticks.unwrap_or(0) / 10_000_000;
    let streams = default_source
        .and_then(|s| s.media_streams.clone())
        .or_else(|| item.media_streams.clone());
    if let Some(streams) = streams.as_ref() {
        insert_streamdetails(&tx, primary, streams, duration)?;
    }
    let filename = play_url(
        &item.id,
        default_source
            .filter(|_| sources.len() > 1)
            .map(|s| s.id.as_str()),
    );
    tx.execute(
        "UPDATE files SET strFilename=?1 WHERE idFile=?2",
        params![filename, primary],
    )?;
    let default_id = default_source.map(|s| s.id.as_str()).unwrap_or("");
    let mut removed = Vec::new();
    if sources.len() > 1 {
        let path_id = if media_type == "movie" {
            cache.movie_path_id
        } else {
            cache.tv_path_id
        };
        let date_added = item_date_added(item);
        let mut kept = Vec::new();
        for source in sources
            .iter()
            .filter(|s| !s.id.eq_ignore_ascii_case(default_id))
        {
            if let Some((file_id, _)) = existing.iter().find(|(file_id, name)| {
                !kept.contains(file_id)
                    && source_id_from_filename(name)
                        .is_some_and(|id| id.eq_ignore_ascii_case(&source.id))
            }) {
                kept.push(*file_id);
                let type_id =
                    ensure_version_type(&tx, source, cache.caps.video_asset_type_version)?;
                tx.execute(
                    "UPDATE videoversion SET idType=?1 WHERE idFile=?2",
                    params![type_id, file_id],
                )?;
                tx.execute(
                    "DELETE FROM streamdetails WHERE idFile=?1",
                    params![file_id],
                )?;
                if let Some(streams) = source.media_streams.as_ref() {
                    insert_streamdetails(&tx, *file_id, streams, duration)?;
                }
            } else {
                insert_source_file(
                    &tx,
                    &mut cache,
                    &item.id,
                    row.kodi_id,
                    source,
                    duration,
                    path_id,
                    media_type,
                    &date_added,
                )?;
            }
        }
        for (file_id, _) in &existing {
            if !kept.contains(file_id) {
                tx.execute("DELETE FROM files WHERE idFile=?1", params![file_id])?;
                removed.push(*file_id);
            }
        }
    } else {
        for (file_id, _) in &existing {
            tx.execute("DELETE FROM files WHERE idFile=?1", params![file_id])?;
            removed.push(*file_id);
        }
    }
    tx.commit()?;
    MapDb::release_version_files(map_path, &removed)?;
    // `Some` is the authoritative source list, including a single remaining version.
    // `None` means the payload omitted sources, so existing aliases stay in place.
    if item.media_sources.is_some() {
        MapDb::reconcile_siblings(map_path, &item.id, &item_sibling_pairs(item))?;
    }
    Ok(())
}

fn resolve_file_id(conn: &Connection, map_path: &Path, jellyfin_id: &str) -> Result<Option<i64>> {
    if let Some(row) = MapDb::lookup(map_path, jellyfin_id)? {
        return Ok((row.file_id > 0).then_some(row.file_id));
    }
    if let Some(primary_id) = MapDb::lookup_sibling(map_path, jellyfin_id)?
        && let Some(row) = MapDb::lookup(map_path, &primary_id)?
    {
        return Ok((row.file_id > 0).then_some(row.file_id));
    }
    let pattern = format!("%{jellyfin_id}%");
    let mut stmt =
        conn.prepare("SELECT idFile, strFilename FROM files WHERE strFilename LIKE ?1")?;
    let rows = stmt.query_map(params![pattern], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (fid, fname) = row?;
        if filename_owns(&fname, jellyfin_id)
            || source_id_from_filename(&fname).as_deref() == Some(jellyfin_id)
        {
            if let Ok((id_media, media_type)) = conn.query_row(
                "SELECT idMedia, media_type FROM videoversion WHERE idFile=?1 LIMIT 1",
                params![fid],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            ) {
                let primary_fid: std::result::Result<i64, _> = if media_type == "movie" {
                    conn.query_row(
                        "SELECT idFile FROM movie WHERE idMovie=?1",
                        params![id_media],
                        |r| r.get(0),
                    )
                } else {
                    conn.query_row(
                        "SELECT idFile FROM episode WHERE idEpisode=?1",
                        params![id_media],
                        |r| r.get(0),
                    )
                };
                if let Ok(pfid) = primary_fid
                    && pfid > 0
                {
                    return Ok(Some(pfid));
                }
            }
            return Ok((fid > 0).then_some(fid));
        }
    }
    Ok(None)
}

/// Resolve a Jellyfin item ID (or sibling alias) to the canonical mapped item ID.
pub fn canonical_mapped_id(map_path: &Path, jellyfin_id: &str) -> Result<Option<String>> {
    if MapDb::lookup(map_path, jellyfin_id)?.is_some() {
        return Ok(Some(jellyfin_id.to_string()));
    }
    MapDb::lookup_sibling(map_path, jellyfin_id)
}

pub fn apply_item_userdata(
    videos: &Path,
    map_path: &Path,
    jellyfin_id: &str,
    item: &JellyfinItem,
) -> Result<()> {
    apply_item_userdata_checked(videos, map_path, jellyfin_id, item).map(|_| ())
}

pub fn apply_item_userdata_checked(
    videos: &Path,
    map_path: &Path,
    jellyfin_id: &str,
    item: &JellyfinItem,
) -> Result<bool> {
    if item.user_data.is_none() || !videos.exists() {
        return Ok(false);
    }
    let mut conn = Connection::open(videos)?;
    conn.busy_timeout(std::time::Duration::from_secs(8))?;
    let Some(file_id) = resolve_file_id(&conn, map_path, jellyfin_id)? else {
        return Ok(false);
    };
    let (play_count, last_played, pos) = userdata(item);
    let dur = item.runtime_ticks.unwrap_or(0) / 10_000_000;
    let tx = conn.transaction()?;
    let updated = tx.execute(
        "UPDATE files SET playCount=?1, lastPlayed=?2 WHERE idFile=?3",
        params![play_count, last_played, file_id],
    )?;
    if updated == 0 {
        return Ok(false);
    }
    tx.execute(
        "DELETE FROM bookmark WHERE idFile=?1 AND type=1",
        params![file_id],
    )?;
    if pos > 0 {
        tx.execute(
            "INSERT INTO bookmark (idFile, timeInSeconds, totalTimeInSeconds, player, type) VALUES (?1,?2,?3,'VideoPlayer',1)",
            params![file_id, pos as f64, dur as f64],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

pub fn apply_playback(
    videos: &Path,
    map_path: &Path,
    jellyfin_id: &str,
    pos_secs: f64,
    duration_secs: f64,
) -> Result<bool> {
    apply_playback_inner(videos, map_path, jellyfin_id, pos_secs, duration_secs, true)
}

pub fn apply_playback_without_increment(
    videos: &Path,
    map_path: &Path,
    jellyfin_id: &str,
    pos_secs: f64,
    duration_secs: f64,
) -> Result<bool> {
    apply_playback_inner(
        videos,
        map_path,
        jellyfin_id,
        pos_secs,
        duration_secs,
        false,
    )
}

fn apply_playback_inner(
    videos: &Path,
    map_path: &Path,
    jellyfin_id: &str,
    pos_secs: f64,
    duration_secs: f64,
    allow_increment: bool,
) -> Result<bool> {
    if !videos.exists() {
        return Ok(false);
    }
    let mut conn = Connection::open(videos)?;
    conn.busy_timeout(std::time::Duration::from_secs(8))?;
    let Some(file_id) = resolve_file_id(&conn, map_path, jellyfin_id)? else {
        return Ok(false);
    };
    let tx = conn.transaction()?;
    let played = duration_secs > 0.0 && pos_secs / duration_secs >= 0.90;
    let applied = if played {
        let sql = if allow_increment {
            "UPDATE files SET playCount = COALESCE(playCount,0)+1, lastPlayed = datetime('now') WHERE idFile=?1"
        } else {
            "UPDATE files SET playCount = COALESCE(NULLIF(playCount,0),1), lastPlayed = datetime('now') WHERE idFile=?1"
        };
        let updated = tx.execute(sql, params![file_id])?;
        if updated == 0 {
            false
        } else {
            tx.execute(
                "DELETE FROM bookmark WHERE idFile=?1 AND type=1",
                params![file_id],
            )?;
            true
        }
    } else if pos_secs > 0.0 {
        let updated = tx.execute(
            "UPDATE files SET lastPlayed = datetime('now') WHERE idFile=?1",
            params![file_id],
        )?;
        if updated == 0 {
            false
        } else {
            tx.execute(
                "DELETE FROM bookmark WHERE idFile=?1 AND type=1",
                params![file_id],
            )?;
            tx.execute(
                "INSERT INTO bookmark (idFile, timeInSeconds, totalTimeInSeconds, player, type) VALUES (?1,?2,?3,'VideoPlayer',1)",
                params![file_id, pos_secs, duration_secs],
            )?;
            true
        }
    } else {
        false
    };
    tx.commit()?;
    Ok(applied)
}

/// Copy exact local playback state (`files.playCount`, `files.lastPlayed`, and
/// resume `bookmark` where `type = 1`) from the live DB pair into the staged
/// DB pair for each specified Jellyfin item ID.
///
/// Must be called while holding the exclusive map swap lock so no stop write
/// can land between reading live state and swapping the staged DBs into place.
/// Idempotent across retries because it copies the exact persisted values.
pub fn rebase_local_playback_state(
    live_videos: &Path,
    live_map: &Path,
    staging_videos: &Path,
    staging_map: &Path,
    item_ids: &[String],
) -> Result<usize> {
    if item_ids.is_empty()
        || !live_videos.exists()
        || !staging_videos.exists()
        || !live_map.exists()
        || !staging_map.exists()
    {
        return Ok(0);
    }
    let live_conn =
        Connection::open_with_flags(live_videos, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    use rusqlite::OptionalExtension;
    live_conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let mut staging_conn = Connection::open(staging_videos)?;
    staging_conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let tx = staging_conn.transaction()?;
    let mut rebased = 0usize;
    for item_id in item_ids {
        let Some(live_file_id) = resolve_file_id(&live_conn, live_map, item_id)? else {
            continue;
        };
        let Some(staging_file_id) = resolve_file_id(&tx, staging_map, item_id)? else {
            continue;
        };
        let row: Option<(Option<i64>, Option<String>)> = live_conn
            .query_row(
                "SELECT playCount, lastPlayed FROM files WHERE idFile = ?1",
                params![live_file_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((play_count, last_played)) = row else {
            continue;
        };
        let bookmark: Option<(f64, f64, String)> = live_conn
            .query_row(
                "SELECT timeInSeconds, totalTimeInSeconds, COALESCE(player, 'VideoPlayer') \
                 FROM bookmark WHERE idFile = ?1 AND type = 1 LIMIT 1",
                params![live_file_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        tx.execute(
            "UPDATE files SET playCount = ?1, lastPlayed = ?2 WHERE idFile = ?3",
            params![play_count, last_played, staging_file_id],
        )?;
        tx.execute(
            "DELETE FROM bookmark WHERE idFile = ?1 AND type = 1",
            params![staging_file_id],
        )?;
        if let Some((time_secs, total_secs, player)) = bookmark {
            tx.execute(
                "INSERT INTO bookmark (idFile, timeInSeconds, totalTimeInSeconds, player, type) \
                 VALUES (?1, ?2, ?3, ?4, 1)",
                params![staging_file_id, time_secs, total_secs, player],
            )?;
        }
        rebased += 1;
    }
    tx.commit()?;
    Ok(rebased)
}

pub fn search_local(
    videos: &Path,
    map_path: &Path,
    term: &str,
    limit: i64,
) -> Result<Vec<LocalHit>> {
    if term.trim().is_empty()
        || !videos.exists()
        || !map_path.exists()
        || !map_has_kodi_id(map_path)?
    {
        return Ok(Vec::new());
    }
    let like = format!("%{}%", escape_like(term.trim()));
    let conn = Connection::open_with_flags(videos, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute(
        "ATTACH DATABASE ?1 AS jkmap",
        params![map_path.to_string_lossy()],
    )?;
    let tx = conn.unchecked_transaction()?;
    let mut stmt = tx.prepare(
        "SELECT jellyfin_id, kind, title, year, plot, media_id, votes, rating FROM (
            SELECT m.jellyfin_id AS jellyfin_id, 'movie' AS kind, mo.c00 AS title,
                   CAST(mo.c07 AS INTEGER) AS year, mo.c01 AS plot,
                   mo.idMovie AS media_id, COALESCE(r.votes, 0) AS votes,
                   COALESCE(r.rating, 0) AS rating
            FROM movie mo
            JOIN jkmap.map m ON m.kind='movie' AND m.kodi_id = mo.idMovie
            LEFT JOIN rating r ON r.rating_id = mo.c05
            WHERE mo.c00 LIKE ?1 ESCAPE '\\'
            UNION ALL
            SELECT m.jellyfin_id, 'tvshow', tv.c00, 0, tv.c01,
                   tv.idShow, COALESCE(r.votes, 0), COALESCE(r.rating, 0)
            FROM tvshow tv
            JOIN jkmap.map m ON m.kind='tvshow' AND m.kodi_id = tv.idShow
            LEFT JOIN rating r ON r.rating_id = tv.c04
            WHERE tv.c00 LIKE ?1 ESCAPE '\\'
            UNION ALL
            SELECT m.jellyfin_id, 'episode', ep.c00, 0, ep.c01,
                   ep.idEpisode, COALESCE(r.votes, 0), COALESCE(r.rating, 0)
            FROM episode ep
            JOIN jkmap.map m ON m.kind='episode' AND m.kodi_id = ep.idEpisode
            LEFT JOIN rating r ON r.rating_id = ep.c03
            WHERE ep.c00 LIKE ?1 ESCAPE '\\'
         ) LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![like, limit], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i32>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, i32>(6)?,
            r.get::<_, f64>(7)?,
        ))
    })?;
    let mut hits = Vec::new();
    for row in rows {
        hits.push(row?);
    }
    drop(stmt);
    let mut art_stmt = tx.prepare(
        "SELECT type, url FROM art WHERE media_type=?1 AND media_id=?2",
    )?;
    let mut out = Vec::with_capacity(hits.len());
    for (jellyfin_id, kind, title, year, plot, media_id, votes, rating) in hits {
        let media_type = match kind.as_str() {
            "tvshow" => "tvshow",
            "episode" => "episode",
            _ => "movie",
        };
        let art_rows = art_stmt.query_map(params![media_type, media_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut art = FxHashMap::default();
        for row in art_rows {
            let (kind, url) = row?;
            art.insert(kind, url);
        }
        out.push(LocalHit {
            jellyfin_id,
            kind,
            title,
            year,
            plot,
            rating,
            votes,
            art,
        });
    }
    drop(art_stmt);
    tx.commit()?;
    Ok(out)
}

fn map_has_kodi_id(path: &Path) -> Result<bool> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let mut stmt = conn.prepare("PRAGMA table_info(map)")?;
    let cols = stmt.query_map([], |r| r.get::<_, String>(1))?;
    for col in cols {
        if col? == "kodi_id" {
            return Ok(true);
        }
    }
    Ok(false)
}

fn escape_like(term: &str) -> String {
    term.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryIdentity {
    pub server_id: String,
    pub user_id: String,
    pub server_url: String,
}

fn url_matches_base(url: &str, base: &str) -> bool {
    url == base
        || url
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('?'))
}

/// Recognizes the generated artwork route (`/Items/<id>/Images/...`) relative
/// to a base URL, so a nested new base (for example `host` -> `host/Items`)
/// does not mistake a genuine old artwork URL for an already-migrated one.
fn is_generated_artwork_url_under(url: &str, base: &str) -> bool {
    url_matches_base(url, base)
        && url.strip_prefix(base).is_some_and(|rest| {
            rest.starts_with("/Items/") && rest.contains("/Images/")
        })
}

pub fn rewrite_art_urls_in_place(
    kodi_db_path: &Path,
    old_base: &str,
    new_base: &str,
) -> Result<usize> {
    let old_base = old_base.trim_end_matches('/');
    let new_base = new_base.trim_end_matches('/');
    if old_base.is_empty() || new_base.is_empty() || old_base == new_base {
        return Ok(0);
    }
    if !kodi_db_path.exists() {
        return Ok(0);
    }
    // When the bases are nested (e.g. https://host -> https://host/jellyfin or
    // the reverse), a retry after a partially committed migration must not
    // rewrite already-migrated URLs a second time.
    let new_nested_under_old = new_base
        .strip_prefix(old_base)
        .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('?'));
    let old_nested_under_new = old_base
        .strip_prefix(new_base)
        .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('?'));
    let mut conn = Connection::open(kodi_db_path)?;
    conn.busy_timeout(std::time::Duration::from_secs(8))?;
    let tx = conn.transaction()?;
    let rows: Vec<(i64, String)> = {
        let mut stmt = tx.prepare("SELECT rowid, url FROM art")?;
        let mapped = stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in mapped {
            let (rowid, url) = row?;
            let already_migrated = if new_nested_under_old {
                is_generated_artwork_url_under(&url, new_base)
            } else if old_nested_under_new {
                is_generated_artwork_url_under(&url, new_base)
                    && !is_generated_artwork_url_under(&url, old_base)
            } else {
                false
            };
            if url_matches_base(&url, old_base) && !already_migrated {
                out.push((rowid, url));
            }
        }
        out
    };
    let mut updated = 0usize;
    {
        let mut stmt = tx.prepare("UPDATE art SET url=?1 WHERE rowid=?2")?;
        for (rowid, url) in rows {
            let replacement = format!("{new_base}{}", &url[old_base.len()..]);
            stmt.execute(params![replacement, rowid])?;
            updated += 1;
        }
    }
    tx.commit()?;
    Ok(updated)
}

/// Manual schema/content version of the generated Kodi video DB and map DB.
/// Bump this integer whenever the contents or schema written into the Kodi DB
/// or map DB change in a way that requires existing libraries to rebuild.
pub const LIBRARY_FORMAT_VERSION: u32 = 1;

/// Meta key in the map DB storing the stamped [`LIBRARY_FORMAT_VERSION`].
pub const LIBRARY_FORMAT_VERSION_META_KEY: &str = "library_format_version";

pub struct MapDb;

impl MapDb {
    pub fn count(path: &Path) -> Result<u64> {
        if !path.exists() {
            return Ok(0);
        }
        let conn = open_map_db(path)?;
        // Prefer `last_count` meta written by full sync; fall back to counting rows in `map`.
        if let Ok(v) = conn.query_row("SELECT v FROM meta WHERE k = 'last_count'", [], |r| {
            r.get::<_, String>(0)
        }) && let Ok(n) = v.parse::<u64>()
        {
            return Ok(n);
        }
        match conn.query_row("SELECT COUNT(*) FROM map", [], |r| r.get::<_, i64>(0)) {
            Ok(n) => Ok(n.max(0) as u64),
            // A DB without a map table is an empty population, not an error.
            Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
                if msg.contains("no such table") =>
            {
                Ok(0)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Current population from the live `map` table. Deltas keep this current, whereas
    /// `last_count` meta is only rewritten by a full sync, so this is the correct baseline
    /// for shrink protection.
    pub fn map_row_count(path: &Path) -> Result<u64> {
        // `try_exists` distinguishes a genuinely absent map from a metadata error
        // (e.g. permission denied), which must not be treated as an empty population.
        if !path.try_exists()? {
            return Ok(0);
        }
        let conn = open_map_db(path)?;
        match conn.query_row("SELECT COUNT(*) FROM map", [], |r| r.get::<_, i64>(0)) {
            Ok(n) => Ok(n.max(0) as u64),
            // A DB without a map table is an empty population, not an error.
            Err(rusqlite::Error::SqliteFailure(_, Some(ref msg))) if msg.contains("no such table") => {
                Ok(0)
            }
            Err(e) => Err(e.into()),
        }
    }

    #[cfg(test)]
    pub fn rebuild_from_pass(
        path: &Path,
        count: u64,
        rows: &[MapEntry],
        delta_boundary: &str,
    ) -> Result<()> {
        Self::rebuild_and_finalize(path, count, rows, &[], false, delta_boundary)
    }

    /// Rebuild the map + sibling tables and set all meta keys in a single transaction, so a
    /// crash can never leave a rebuilt map without its sibling rows or marker.
    pub fn rebuild_and_finalize(
        path: &Path,
        count: u64,
        rows: &[MapEntry],
        siblings: &[(String, String)],
        sibling_map_complete: bool,
        delta_boundary: &str,
    ) -> Result<()> {
        Self::rebuild_and_finalize_inner(
            path,
            count,
            rows,
            siblings,
            sibling_map_complete,
            delta_boundary,
            None,
        )
    }

    pub fn rebuild_and_finalize_with_identity(
        path: &Path,
        count: u64,
        rows: &[MapEntry],
        siblings: &[(String, String)],
        sibling_map_complete: bool,
        delta_boundary: &str,
        identity: &LibraryIdentity,
    ) -> Result<()> {
        Self::rebuild_and_finalize_inner(
            path,
            count,
            rows,
            siblings,
            sibling_map_complete,
            delta_boundary,
            Some(identity),
        )
    }

    fn rebuild_and_finalize_inner(
        path: &Path,
        count: u64,
        rows: &[MapEntry],
        siblings: &[(String, String)],
        sibling_map_complete: bool,
        delta_boundary: &str,
        identity: Option<&LibraryIdentity>,
    ) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = open_map_db(path)?;
        let tx = conn.transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT);
             DELETE FROM meta WHERE k='sibling_map_v';
             DROP TABLE IF EXISTS map;
             CREATE TABLE map (
               jellyfin_id TEXT PRIMARY KEY,
               kind TEXT NOT NULL,
               kodi_id INTEGER NOT NULL,
               file_id INTEGER NOT NULL
             );
             DROP TABLE IF EXISTS sibling_map;
             CREATE TABLE sibling_map (
               sibling_id TEXT PRIMARY KEY,
               primary_id TEXT NOT NULL
             );",
        )?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES (?1,?2,?3,?4)",
            )?;
            for row in rows {
                stmt.execute(params![row.jellyfin_id, row.kind, row.kodi_id, row.file_id])?;
            }
        }
        if !siblings.is_empty() {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO sibling_map (sibling_id, primary_id) VALUES (?1, ?2)",
            )?;
            for (sib_id, primary_id) in siblings {
                stmt.execute(params![sib_id, primary_id])?;
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta (k,v) VALUES ('last_count', ?1)",
            params![count.to_string()],
        )?;
        let now = chrono::Utc::now().to_rfc3339();
        tx.execute(
            "INSERT OR REPLACE INTO meta (k,v) VALUES ('last_full_sync', ?1)",
            params![&now],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (k,v) VALUES ('last_delta', ?1)",
            params![delta_boundary],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (k,v) VALUES (?1, ?2)",
            params![
                LIBRARY_FORMAT_VERSION_META_KEY,
                LIBRARY_FORMAT_VERSION.to_string()
            ],
        )?;
        if sibling_map_complete {
            tx.execute(
                "INSERT OR REPLACE INTO meta (k,v) VALUES ('sibling_map_v','1')",
                [],
            )?;
        }
        if let Some(identity) = identity {
            for (key, value) in [
                ("server_id", &identity.server_id),
                ("user_id", &identity.user_id),
                ("server_url", &identity.server_url),
            ] {
                tx.execute(
                    "INSERT OR REPLACE INTO meta (k,v) VALUES (?1, ?2)",
                    params![key, value],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn library_identity(path: &Path) -> Result<Option<LibraryIdentity>> {
        let Some(server_id) = Self::get_meta(path, "server_id")? else {
            return Ok(None);
        };
        if server_id.is_empty() {
            return Ok(None);
        }
        let user_id = Self::get_meta(path, "user_id")?.unwrap_or_default();
        if user_id.is_empty() {
            return Ok(None);
        }
        let server_url = Self::get_meta(path, "server_url")?.unwrap_or_default();
        Ok(Some(LibraryIdentity {
            server_id,
            user_id,
            server_url,
        }))
    }

    /// Read the map row count and library identity in one read transaction.
    pub fn library_snapshot(path: &Path) -> Result<(u64, Option<LibraryIdentity>)> {
        let conn = open_map_db(path)?;
        let tx = conn.unchecked_transaction()?;
        let count: u64 = match tx.query_row("SELECT COUNT(*) FROM map", [], |row| {
            row.get::<_, i64>(0)
        }) {
            Ok(n) => n.max(0) as u64,
            Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
                if msg.contains("no such table") =>
            {
                0
            }
            Err(e) => return Err(e.into()),
        };
        let get = |key: &str| -> Result<Option<String>> {
            let mut stmt = match tx.prepare("SELECT v FROM meta WHERE k=?1") {
                Ok(s) => s,
                Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
                    if msg.contains("no such table") =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e.into()),
            };
            let mut rows = stmt.query(params![key])?;
            if let Some(row) = rows.next()? {
                return Ok(Some(row.get(0)?));
            }
            Ok(None)
        };
        let identity = match get("server_id")? {
            Some(server_id) if !server_id.is_empty() => {
                let user_id = get("user_id")?.unwrap_or_default();
                if user_id.is_empty() {
                    None
                } else {
                    let server_url = get("server_url")?.unwrap_or_default();
                    Some(LibraryIdentity {
                        server_id,
                        user_id,
                        server_url,
                    })
                }
            }
            _ => None,
        };
        tx.commit()?;
        Ok((count, identity))
    }

    pub fn library_identity_strict(path: &Path) -> Result<Option<LibraryIdentity>> {
        let Some(server_id) = Self::get_meta_strict(path, "server_id")? else {
            return Ok(None);
        };
        if server_id.is_empty() {
            return Ok(None);
        }
        let user_id = Self::get_meta_strict(path, "user_id")?.unwrap_or_default();
        if user_id.is_empty() {
            return Ok(None);
        }
        let server_url = Self::get_meta_strict(path, "server_url")?.unwrap_or_default();
        Ok(Some(LibraryIdentity {
            server_id,
            user_id,
            server_url,
        }))
    }

    pub fn set_library_identity(path: &Path, identity: &LibraryIdentity) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = open_map_db(path)?;
        let tx = conn.transaction()?;
        tx.execute(
            "CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT)",
            [],
        )?;
        for (key, value) in [
            ("server_id", &identity.server_id),
            ("user_id", &identity.user_id),
            ("server_url", &identity.server_url),
        ] {
            tx.execute(
                "INSERT OR REPLACE INTO meta (k,v) VALUES (?1, ?2)",
                params![key, value],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_meta(path: &Path, key: &str) -> Result<Option<String>> {
        if !path.exists() {
            return Ok(None);
        }
        let conn = open_map_db(path)?;
        let mut stmt = match conn.prepare("SELECT v FROM meta WHERE k=?1") {
            Ok(s) => s,
            Err(_) => return Ok(None),
        };
        let mut rows = stmt.query(params![key])?;
        if let Some(row) = rows.next()? {
            return Ok(Some(row.get(0)?));
        }
        Ok(None)
    }

    /// Strict metadata lookup: an absent database, table or key returns `None`,
    /// while open/prepare/query errors are propagated so recovery never mistakes
    /// a read error for proof that a value/key is absent.
    pub fn get_meta_strict(path: &Path, key: &str) -> Result<Option<String>> {
        if !path.try_exists()? {
            return Ok(None);
        }
        let conn = open_map_db(path)?;
        let mut stmt = match conn.prepare("SELECT v FROM meta WHERE k=?1") {
            Ok(s) => s,
            Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
                if msg.contains("no such table") =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        match stmt.query_row(params![key], |r| r.get::<_, String>(0)) {
            Ok(value) => Ok(Some(value)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn set_meta_durable(path: &Path, key: &str, value: &str) -> Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA synchronous=FULL;")?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT)",
            [],
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO meta (k,v) VALUES (?1, ?2)",
            params![key, value],
        )?;
        let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        drop(conn);
        std::fs::File::open(path)?.sync_all()?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
            && let Ok(dir) = std::fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    pub fn set_meta(path: &Path, key: &str, value: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = open_map_db(path)?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT)",
            [],
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO meta (k,v) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn lookup(path: &Path, jellyfin_id: &str) -> Result<Option<MappedRow>> {
        if !path.exists() {
            return Ok(None);
        }
        let conn = open_map_db(path)?;
        let mut stmt =
            conn.prepare("SELECT kind, kodi_id, file_id FROM map WHERE jellyfin_id=?1")?;
        let mut rows = stmt.query(params![jellyfin_id])?;
        if let Some(row) = rows.next()? {
            return Ok(Some(MappedRow {
                kind: row.get(0)?,
                kodi_id: row.get(1)?,
                file_id: row.get(2)?,
            }));
        }
        Ok(None)
    }

    pub fn lookup_sibling(path: &Path, sibling_id: &str) -> Result<Option<String>> {
        if !path.exists() {
            return Ok(None);
        }
        let conn = open_map_db(path)?;
        let mut stmt = match conn.prepare("SELECT primary_id FROM sibling_map WHERE sibling_id=?1")
        {
            Ok(s) => s,
            Err(_) => return Ok(None),
        };
        let mut rows = stmt.query(params![sibling_id])?;
        if let Some(row) = rows.next()? {
            return Ok(Some(row.get(0)?));
        }
        Ok(None)
    }

    pub fn sibling_ids(path: &Path, primary_id: &str) -> Result<Vec<String>> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let conn = open_map_db(path)?;
        let mut stmt = match conn.prepare("SELECT sibling_id FROM sibling_map WHERE primary_id=?1")
        {
            Ok(stmt) => stmt,
            Err(_) => return Ok(Vec::new()),
        };
        let rows = stmt.query_map(params![primary_id], |r| r.get(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Replace aliases for `primary_id` with `siblings`. Sources absent from the list are removed.
    pub fn reconcile_siblings(
        path: &Path,
        primary_id: &str,
        siblings: &[(String, String)],
    ) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = open_map_db(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS sibling_map (
               sibling_id TEXT PRIMARY KEY,
               primary_id TEXT NOT NULL
             );",
        )?;
        let tx = conn.transaction()?;
        let keep: std::collections::HashSet<&str> =
            siblings.iter().map(|(sib, _)| sib.as_str()).collect();
        let existing = {
            let mut stmt = tx.prepare("SELECT sibling_id FROM sibling_map WHERE primary_id=?1")?;
            let rows = stmt.query_map(params![primary_id], |r| r.get::<_, String>(0))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        for sib in existing {
            if !keep.contains(sib.as_str()) {
                tx.execute(
                    "DELETE FROM sibling_map WHERE sibling_id=?1 AND primary_id=?2",
                    params![sib, primary_id],
                )?;
            }
        }
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO sibling_map (sibling_id, primary_id) VALUES (?1, ?2)",
            )?;
            for (sib_id, owner) in siblings {
                stmt.execute(params![sib_id, owner])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_siblings(path: &Path, siblings: &[(String, String)]) -> Result<()> {
        if siblings.is_empty() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = open_map_db(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS sibling_map (
               sibling_id TEXT PRIMARY KEY,
               primary_id TEXT NOT NULL
             );",
        )?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO sibling_map (sibling_id, primary_id) VALUES (?1, ?2)",
            )?;
            for (sib_id, primary_id) in siblings {
                stmt.execute(params![sib_id, primary_id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_rows(path: &Path, rows: &[MapEntry]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = open_map_db(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS map (
               jellyfin_id TEXT PRIMARY KEY,
               kind TEXT NOT NULL,
               kodi_id INTEGER NOT NULL,
               file_id INTEGER NOT NULL
             );",
        )?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES (?1,?2,?3,?4)",
            )?;
            for row in rows {
                stmt.execute(params![row.jellyfin_id, row.kind, row.kodi_id, row.file_id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn release_version_files(path: &Path, file_ids: &[i64]) -> Result<()> {
        if !path.exists() || file_ids.is_empty() {
            return Ok(());
        }
        let conn = open_map_db(path)?;
        for file_id in file_ids {
            conn.execute(
                "UPDATE map SET file_id=0 WHERE file_id=?1 AND kind='movieversion'",
                params![file_id],
            )?;
        }
        Ok(())
    }

    pub fn remove(path: &Path, jellyfin_id: &str) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        let conn = open_map_db(path)?;
        conn.execute("DELETE FROM map WHERE jellyfin_id=?1", params![jellyfin_id])?;
        let _ = conn.execute(
            "DELETE FROM sibling_map WHERE sibling_id=?1 OR primary_id=?1",
            params![jellyfin_id],
        );
        Ok(())
    }

    pub fn has_other_kodi_mapping(
        path: &Path,
        kind: &str,
        kodi_id: i64,
        jellyfin_id: &str,
    ) -> Result<bool> {
        if !path.exists() {
            return Ok(false);
        }
        let conn = open_map_db(path)?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM map WHERE kind=?1 AND kodi_id=?2 AND jellyfin_id<>?3",
            params![kind, kodi_id, jellyfin_id],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn pending_cleanup(path: &Path, jellyfin_id: &str) -> Result<Vec<(String, i64)>> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let conn = open_map_db(path)?;
        let exists: i64 = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='pending_delete_cleanup')",
            [],
            |r| r.get(0),
        )?;
        if exists == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(
            "SELECT kind, kodi_id FROM pending_delete_cleanup WHERE jellyfin_id=?1",
        )?;
        let rows = stmt.query_map(params![jellyfin_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn record_pending_cleanup(
        path: &Path,
        jellyfin_id: &str,
        targets: &[(String, i64)],
    ) -> Result<()> {
        if targets.is_empty() {
            return Ok(());
        }
        let mut conn = open_map_db(path)?;
        conn.execute_batch(PENDING_DELETE_CLEANUP_DDL)?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO pending_delete_cleanup (jellyfin_id, kind, kodi_id) VALUES (?1,?2,?3)",
            )?;
            for (kind, kodi_id) in targets {
                stmt.execute(params![jellyfin_id, kind, kodi_id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn finish_delete_mapping(
        path: &Path,
        jellyfin_id: &str,
        targets: &[(String, i64)],
    ) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        let mut conn = open_map_db(path)?;
        conn.execute_batch(PENDING_DELETE_CLEANUP_DDL)?;
        let tx = conn.transaction()?;
        let mut all: Vec<(String, i64)> = {
            let mut stmt = tx.prepare(
                "SELECT kind, kodi_id FROM pending_delete_cleanup WHERE jellyfin_id=?1",
            )?;
            let rows = stmt.query_map(params![jellyfin_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        for target in targets {
            if !all
                .iter()
                .any(|(kind, kodi_id)| kind == &target.0 && kodi_id == &target.1)
            {
                all.push(target.clone());
            }
        }
        remove_kodi_targets_tx(&tx, &all)?;
        tx.execute("DELETE FROM map WHERE jellyfin_id=?1", params![jellyfin_id])?;
        tx.execute(
            "DELETE FROM sibling_map WHERE sibling_id=?1 OR primary_id=?1",
            params![jellyfin_id],
        )?;
        tx.execute(
            "DELETE FROM pending_delete_cleanup WHERE jellyfin_id=?1",
            params![jellyfin_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn remove_many_by_kodi(path: &Path, targets: &[(&str, i64)]) -> Result<()> {
        if targets.is_empty() || !path.exists() {
            return Ok(());
        }
        let mut conn = open_map_db(path)?;
        let tx = conn.transaction()?;
        let owned: Vec<(String, i64)> = targets
            .iter()
            .map(|(kind, kodi_id)| ((*kind).to_string(), *kodi_id))
            .collect();
        remove_kodi_targets_tx(&tx, &owned)?;
        tx.commit()?;
        Ok(())
    }
}

const PENDING_DELETE_CLEANUP_DDL: &str = "CREATE TABLE IF NOT EXISTS pending_delete_cleanup (
    jellyfin_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    kodi_id INTEGER NOT NULL,
    PRIMARY KEY (jellyfin_id, kind, kodi_id)
);";

fn remove_kodi_targets_tx(
    tx: &rusqlite::Transaction<'_>,
    targets: &[(String, i64)],
) -> Result<()> {
    for (kind, kodi_id) in targets {
        let jf_ids: Vec<String> = {
            let mut stmt =
                tx.prepare_cached("SELECT jellyfin_id FROM map WHERE kind=?1 AND kodi_id=?2")?;
            let rows = stmt.query_map(params![kind, kodi_id], |r| r.get::<_, String>(0))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        for jf_id in jf_ids {
            tx.execute(
                "DELETE FROM sibling_map WHERE sibling_id=?1 OR primary_id=?1",
                params![jf_id],
            )?;
        }
        tx.execute(
            "DELETE FROM map WHERE kind=?1 AND kodi_id=?2",
            params![kind, kodi_id],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::jellyfin::types::{MediaSource, MediaStream};

    #[test]
    fn insert_movie_populates_streamdetails() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("test_schema.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();

        let cfg = Config::default();
        let client = JellyfinClient::new(&cfg).unwrap();

        let item = JellyfinItem {
            id: "m1".into(),
            name: "Test Movie 4K".into(),
            item_type: "Movie".into(),
            overview: Some("Plot".into()),
            year: Some(2024),
            premiered: Some("2024-01-01".into()),
            date_created: None,
            runtime_ticks: Some(7200 * 10_000_000),
            mpaa: Some("PG-13".into()),
            community_rating: Some(8.5),
            vote_count: Some(77),
            image_tags: Some(serde_json::Map::from_iter([(
                "Primary".into(),
                serde_json::json!("p1"),
            )])),
            genres: Some(vec!["Action".into()]),
            studios: None,
            people: None,
            user_data: None,
            series_id: None,
            series_name: None,
            parent_id: None,
            season_id: None,
            parent_index: None,
            index_number: None,
            provider_ids: None,
            media_sources: None,
            media_source_count: None,
            media_streams: Some(vec![
                MediaStream {
                    stream_type: "Video".into(),
                    index: 0,
                    language: Some("eng".into()),
                    codec: Some("hevc".into()),
                    is_external: false,
                    is_text_subtitle: false,
                    supports_external_stream: false,
                    delivery_url: None,
                    is_default: true,
                    is_forced: false,
                    width: Some(3840),
                    height: Some(2160),
                    channels: None,
                    aspect_ratio: Some("16:9".into()),
                    profile: Some("Main 10".into()),
                    video_range_type: Some("DOVI".into()),
                    dv_profile: Some(serde_json::json!(7)),
                },
                MediaStream {
                    stream_type: "Audio".into(),
                    index: 1,
                    language: Some("eng".into()),
                    codec: Some("truehd".into()),
                    is_external: false,
                    is_text_subtitle: false,
                    supports_external_stream: false,
                    delivery_url: None,
                    is_default: true,
                    is_forced: false,
                    width: None,
                    height: None,
                    channels: Some(8),
                    aspect_ratio: None,
                    profile: Some("Dolby TrueHD + Dolby Atmos".into()),
                    video_range_type: None,
                    dv_profile: None,
                },
            ]),
            primary_version_id: None,
            ..Default::default()
        };

        bulk_insert_items(&mut conn, &mut cache, &client, &[item], 15).unwrap();

        let count: i64 = conn
            .query_row("SELECT count(*) FROM streamdetails", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);

        let (v_codec, v_width, v_hdr): (String, i64, String) = conn
            .query_row(
                "SELECT strVideoCodec, iVideoWidth, strHdrType FROM streamdetails WHERE iStreamType = 0",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(v_codec, "hevc");
        assert_eq!(v_width, 3840);
        assert_eq!(v_hdr, "dolbyvision");

        let (a_codec, a_channels): (String, i64) = conn
            .query_row(
                "SELECT strAudioCodec, iAudioChannels FROM streamdetails WHERE iStreamType = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(a_codec, "truehd");
        assert_eq!(a_channels, 8);

        let genre: String = conn
            .query_row(
                "SELECT g.name FROM genre g JOIN genre_link l ON l.genre_id = g.genre_id WHERE l.media_type='movie'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(genre, "Action");
        let outline: String = conn
            .query_row("SELECT c02 FROM movie", [], |r| r.get(0))
            .unwrap();
        assert_eq!(outline, "Plot");

        let map_path = temp.path().join("map.db");
        let rows = cache.take_map();
        MapDb::rebuild_from_pass(&map_path, 1, &rows, "2026-01-01T00:00:00Z").unwrap();
        finalize_staging_db(&mut conn).unwrap();
        drop(conn);
        let hits = search_local(&db_path, &map_path, "Test Movie", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].jellyfin_id, "m1");
        assert_eq!(hits[0].kind, "movie");
        assert_eq!(hits[0].rating, 8.5);
        assert_eq!(hits[0].votes, 77);
        assert_eq!(
            hits[0].art.get("poster").map(String::as_str),
            Some(client.image_url_tagged("m1", "Primary", 720, Some("p1")).as_str())
        );

        let old_map = temp.path().join("old_map.db");
        let old = Connection::open(&old_map).unwrap();
        old.execute_batch(
            "CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY, kind TEXT);
             INSERT INTO map (jellyfin_id, kind) VALUES ('m1','movie');",
        )
        .unwrap();
        drop(old);
        let legacy = search_local(&db_path, &old_map, "Test Movie", 10).unwrap();
        assert!(legacy.is_empty());
    }

    #[test]
    fn insert_movie_writes_one_version_per_media_source() {
        use crate::jellyfin::types::{MediaSource, MediaStream};
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("versions.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let client = JellyfinClient::new(&Config::default()).unwrap();
        let video = |height: i32| MediaStream {
            stream_type: "Video".into(),
            height: Some(height),
            codec: Some("hevc".into()),
            ..Default::default()
        };
        let source = |id: &str, height: i32, name: &str| MediaSource {
            id: id.into(),
            name: Some(name.into()),
            bitrate: Some(i64::from(height)),
            media_streams: Some(vec![video(height)]),
            ..Default::default()
        };
        let item = JellyfinItem {
            id: "movie".into(),
            name: "GOAT".into(),
            item_type: "Movie".into(),
            media_sources: Some(vec![
                source("hd", 1080, "GOAT.1080p.mkv"),
                source("uhd", 2160, "GOAT.2160p.mkv"),
            ]),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[item], 0).unwrap();
        let versions: i64 = conn
            .query_row("SELECT COUNT(*) FROM videoversion", [], |r| r.get(0))
            .unwrap();
        assert_eq!(versions, 2);
        let has: i64 = conn
            .query_row("SELECT hasVideoVersions FROM movie_view LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(has, 1);
        let default_file: String = conn
            .query_row(
                "SELECT f.strFilename FROM movie m JOIN files f ON f.idFile = m.idFile",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(default_file.contains("source=uhd"), "{default_file}");
        let files: Vec<String> = conn
            .prepare("SELECT strFilename FROM files")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert!(files.iter().any(|f| f.contains("source=hd")));
        let names: Vec<String> = conn
            .prepare("SELECT name FROM videoversiontype WHERE id != ?1")
            .unwrap()
            .query_map(params![VIDEO_VERSION_ID_DEFAULT], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert!(names.iter().any(|n| n.contains("2160p")));
        assert!(names.iter().any(|n| n.contains("1080p")));
    }

    #[test]
    fn delete_mapped_removes_movie_and_all_alternate_versions() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("test_delete_versions.db");
        let map_path = temp.path().join("test_map.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let cfg = Config::default();
        let client = JellyfinClient::new(&cfg).unwrap();

        let video = |height: i32| MediaStream {
            stream_type: "Video".into(),
            height: Some(height),
            codec: Some("hevc".into()),
            ..Default::default()
        };
        let source = |id: &str, height: i32, name: &str| MediaSource {
            id: id.into(),
            name: Some(name.into()),
            bitrate: Some(i64::from(height)),
            media_streams: Some(vec![video(height)]),
            ..Default::default()
        };
        let item = JellyfinItem {
            id: "m_del".into(),
            name: "Delete Me".into(),
            item_type: "Movie".into(),
            media_sources: Some(vec![
                source("hd", 1080, "Delete.1080p.mkv"),
                source("uhd", 2160, "Delete.2160p.mkv"),
            ]),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[item], 0).unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &cache.take_map(), "2026-01-01T00:00:00Z").unwrap();
        drop(conn);

        delete_mapped(&db_path, &map_path, "m_del").unwrap();

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let movie_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM movie", [], |r| r.get(0))
            .unwrap();
        assert_eq!(movie_count, 0);
        let file_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(file_count, 0);
        let vv_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM videoversion", [], |r| r.get(0))
            .unwrap();
        assert_eq!(vv_count, 0);
    }

    #[test]
    fn series_merging_across_libraries_preserves_all_seasons_and_episodes() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("test_series_merge.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();

        let cfg = Config::default();
        let client = JellyfinClient::new(&cfg).unwrap();

        // 1. Pass 1: Series arrives with UHD series ID
        let series_uhd = JellyfinItem {
            id: "uhd_series_id".into(),
            name: "Blackadder".into(),
            item_type: "Series".into(),
            overview: Some("Cunning plan".into()),
            year: Some(1983),
            premiered: Some("1983-06-15".into()),
            date_created: None,
            runtime_ticks: None,
            mpaa: None,
            community_rating: None,
            genres: None,
            studios: None,
            people: None,
            user_data: None,
            series_id: None,
            series_name: None,
            parent_id: None,
            season_id: None,
            parent_index: None,
            index_number: None,
            provider_ids: None,
            media_sources: None,
            media_source_count: None,
            media_streams: None,
            primary_version_id: None,
            ..Default::default()
        };

        // 2. Pass 2: Season 1 arrives pointing to UHD series ID
        let season_1 = JellyfinItem {
            id: "season_1_id".into(),
            name: "The Black Adder".into(),
            item_type: "Season".into(),
            overview: None,
            year: Some(1983),
            premiered: None,
            date_created: None,
            runtime_ticks: None,
            mpaa: None,
            community_rating: None,
            genres: None,
            studios: None,
            people: None,
            user_data: None,
            series_id: Some("uhd_series_id".into()),
            series_name: Some("Blackadder".into()),
            parent_id: None,
            season_id: None,
            parent_index: None,
            index_number: Some(1),
            provider_ids: None,
            media_sources: None,
            media_source_count: None,
            media_streams: None,
            primary_version_id: None,
            ..Default::default()
        };

        // Season 4 arrives pointing to HD series ID (alternate library ID suppressed in Pass 1)
        let season_4 = JellyfinItem {
            id: "season_4_id".into(),
            name: "Season 4".into(),
            item_type: "Season".into(),
            overview: None,
            year: Some(1989),
            premiered: None,
            date_created: None,
            runtime_ticks: None,
            mpaa: None,
            community_rating: None,
            genres: None,
            studios: None,
            people: None,
            user_data: None,
            series_id: Some("hd_series_id".into()),
            series_name: Some("Blackadder".into()),
            parent_id: None,
            season_id: None,
            parent_index: None,
            index_number: Some(4),
            provider_ids: None,
            media_sources: None,
            media_source_count: None,
            media_streams: None,
            primary_version_id: None,
            ..Default::default()
        };

        // 3. Pass 3: Season 4 episode arrives pointing to HD series ID and season_4_id
        let ep_s4e1 = JellyfinItem {
            id: "ep_s4e1_id".into(),
            name: "Captain Cook".into(),
            item_type: "Episode".into(),
            overview: Some("Episode plot".into()),
            year: Some(1989),
            premiered: Some("1989-09-28".into()),
            date_created: None,
            runtime_ticks: Some(1800 * 10_000_000),
            mpaa: None,
            community_rating: None,
            genres: None,
            studios: None,
            people: None,
            user_data: None,
            series_id: Some("hd_series_id".into()),
            series_name: Some("Blackadder".into()),
            parent_id: None,
            season_id: Some("season_4_id".into()),
            parent_index: Some(4),
            index_number: Some(1),
            provider_ids: None,
            media_sources: None,
            media_source_count: None,
            media_streams: None,
            primary_version_id: None,
            ..Default::default()
        };

        bulk_insert_items(
            &mut conn,
            &mut cache,
            &client,
            &[series_uhd, season_1, season_4, ep_s4e1],
            15,
        )
        .unwrap();

        // Must create EXACTLY ONE tvshow in Kodi library
        let show_count: i64 = conn
            .query_row("SELECT count(*) FROM tvshow", [], |r| r.get(0))
            .unwrap();
        assert_eq!(show_count, 1, "Must merge into a single tvshow row");

        // Must have BOTH seasons under that single show
        let season_count: i64 = conn
            .query_row("SELECT count(*) FROM seasons", [], |r| r.get(0))
            .unwrap();
        assert_eq!(season_count, 2, "Must contain both Season 1 and Season 4");

        // Episode must be linked to the single show and season 4
        let (ep_show, ep_season): (i64, i64) = conn
            .query_row(
                "SELECT idShow, idSeason FROM episode WHERE c00 = 'Captain Cook'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();

        let (expected_show, expected_season4): (i64, i64) = conn
            .query_row(
                "SELECT idShow, idSeason FROM seasons WHERE season = 4",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();

        assert_eq!(ep_show, expected_show);
        assert_eq!(ep_season, expected_season4);
    }

    fn video(height: i32, width: i32, codec: &str) -> MediaStream {
        MediaStream {
            stream_type: "Video".into(),
            height: Some(height),
            width: Some(width),
            codec: Some(codec.into()),
            ..Default::default()
        }
    }

    #[test]
    fn provider_ids_dates_taglines_and_episode_imdb() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("meta.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let client = JellyfinClient::new(&Config::default()).unwrap();
        let movie = JellyfinItem {
            id: "movie-ids".into(),
            name: "Shown Name".into(),
            item_type: "Movie".into(),
            original_title: Some("   ".into()),
            taglines: Some(vec!["a".into(), "b".into()]),
            date_created: Some("2024-05-06T07:08:09.123+00:00".into()),
            premiered: Some("2020-01-02".into()),
            user_data: Some(crate::jellyfin::types::UserData {
                play_count: Some(2),
                played: true,
                position_ticks: None,
                last_played: Some("2024-06-01T12:30:00Z".into()),
            }),
            provider_ids: Some(serde_json::json!({
                "Imdb": "TT123",
                "Tvdb": "11",
                "Tmdb": "22",
                "Anidb": "33",
                "Empty": ""
            })),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[movie], 0).unwrap();
        let types: Vec<(String, String)> = conn
            .prepare("SELECT type, value FROM uniqueid WHERE media_type='movie' ORDER BY type")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            types,
            vec![
                ("anidb".into(), "33".into()),
                ("imdb".into(), "tt123".into()),
                ("tmdb".into(), "22".into()),
                ("tvdb".into(), "11".into()),
            ]
        );
        let default_type: String = conn
            .query_row(
                "SELECT u.type FROM movie m JOIN uniqueid u ON u.uniqueid_id = CAST(m.c09 AS INTEGER)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(default_type, "imdb");
        let (tagline, original, added, played): (String, String, String, String) = conn
            .query_row(
                "SELECT m.c03, m.c16, f.dateAdded, f.lastPlayed FROM movie m JOIN files f ON f.idFile=m.idFile",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(tagline, "a");
        assert_eq!(original, "Shown Name");
        assert_eq!(added, "2024-05-06 07:08:09");
        assert_eq!(played, "2024-06-01 12:30:00");
        assert_eq!(kodi_datetime("2024-01-02"), "2024-01-02 00:00:00");
        assert_eq!(kodi_datetime("2024-01-02T03:04:0éX"), "2024-01-02 03:04:0é");

        let series = JellyfinItem {
            id: "show".into(),
            name: "Show".into(),
            item_type: "Series".into(),
            taglines: Some(vec!["hook".into()]),
            provider_ids: Some(serde_json::json!({"Imdb": "tt0944947", "Tvdb": "9", "Tmdb": "8"})),
            community_rating: Some(9.0),
            ..Default::default()
        };
        let episode = JellyfinItem {
            id: "ep".into(),
            name: "Pilot".into(),
            item_type: "Episode".into(),
            series_id: Some("show".into()),
            series_name: Some("Show".into()),
            parent_index: Some(1),
            index_number: Some(1),
            provider_ids: Some(serde_json::json!({"Imdb": "tt999", "Tvdb": "555", "Tmdb": "777"})),
            media_sources: Some(vec![
                MediaSource {
                    id: "web".into(),
                    name: Some("WEB-DL".into()),
                    bitrate: Some(15_000_000),
                    media_streams: Some(vec![video(2160, 3840, "h264")]),
                    ..Default::default()
                },
                MediaSource {
                    id: "remux".into(),
                    name: Some("Remux".into()),
                    bitrate: Some(60_000_000),
                    media_streams: Some(vec![video(1600, 3840, "hevc")]),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[series, episode], 0).unwrap();
        let ep_ids: Vec<(String, String)> = conn
            .prepare("SELECT type, value FROM uniqueid WHERE media_type='episode' ORDER BY type")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert!(ep_ids.contains(&("imdb".into(), "tt0944947".into())));
        assert!(ep_ids.contains(&("tvdb".into(), "555".into())));
        assert!(!ep_ids.iter().any(|(_, v)| v == "tt999"));
        let c20_type: String = conn
            .query_row(
                "SELECT u.type FROM episode e JOIN uniqueid u ON u.uniqueid_id = CAST(e.c20 AS INTEGER)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(c20_type, "imdb");
        let primary: String = conn
            .query_row(
                "SELECT f.strFilename FROM episode e JOIN files f ON f.idFile=e.idFile",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            primary,
            "plugin://plugin.video.jellykodi/?mode=play&id=ep&source=remux"
        );
        let versions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM videoversion WHERE media_type='episode'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(versions, 2);
        let codec: String = conn
            .query_row(
                "SELECT s.strVideoCodec FROM episode e JOIN streamdetails s ON s.idFile=e.idFile AND s.iStreamType=0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(codec, "hevc");
        let guide: String = conn
            .query_row("SELECT c10 FROM tvshow WHERE c00='Show'", [], |r| r.get(0))
            .unwrap();
        assert!(guide.contains("tt0944947"), "{guide}");
        let tag: String = conn
            .query_row("SELECT tagLine FROM tvshow WHERE c00='Show'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(tag, "hook");

        let show_id: i64 = conn
            .query_row("SELECT idShow FROM tvshow WHERE c00='Show'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let resumed = FkCache::resume(&conn).unwrap();
        assert_eq!(
            resumed.show_imdb.get(&show_id).map(String::as_str),
            Some("tt0944947")
        );

        bulk_insert_items(
            &mut conn,
            &mut cache,
            &client,
            &[JellyfinItem {
                id: "show".into(),
                name: "Show".into(),
                item_type: "Series".into(),
                taglines: Some(vec!["updated".into()]),
                provider_ids: Some(serde_json::json!({"Imdb": "tt0944947", "Tvdb": "9"})),
                community_rating: Some(8.0),
                ..Default::default()
            }],
            0,
        )
        .unwrap();
        let uid_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM uniqueid WHERE media_type='tvshow'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(uid_count, 2);
        let rating_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM rating WHERE media_type='tvshow'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rating_count, 1);
        let tag: String = conn
            .query_row("SELECT tagLine FROM tvshow WHERE c00='Show'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(tag, "updated");

        let empty = JellyfinItem {
            id: "empty-show".into(),
            name: "Empty".into(),
            item_type: "Series".into(),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[empty], 0).unwrap();
        let empty_guide: String = conn
            .query_row("SELECT c10 FROM tvshow WHERE c00='Empty'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(empty_guide, "{}");

        let season = JellyfinItem {
            id: "orphan-season".into(),
            name: "Season 1".into(),
            item_type: "Season".into(),
            series_id: Some("missing-series".into()),
            series_name: Some("Placeholder".into()),
            index_number: Some(1),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[season], 0).unwrap();
        let placeholder: String = conn
            .query_row("SELECT c10 FROM tvshow WHERE c00='Placeholder'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(placeholder, "{}");
    }

    #[test]
    fn backfill_replaces_episode_imdb_and_points_c20() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("backfill.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let client = JellyfinClient::new(&Config::default()).unwrap();
        let series = JellyfinItem {
            id: "show".into(),
            name: "Show".into(),
            item_type: "Series".into(),
            ..Default::default()
        };
        let episode = JellyfinItem {
            id: "ep".into(),
            name: "Pilot".into(),
            item_type: "Episode".into(),
            series_id: Some("show".into()),
            series_name: Some("Show".into()),
            parent_index: Some(1),
            index_number: Some(1),
            provider_ids: Some(serde_json::json!({"Imdb": "tt111", "Tvdb": "555"})),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[series, episode], 0).unwrap();
        let updated = JellyfinItem {
            id: "show".into(),
            name: "Show".into(),
            item_type: "Series".into(),
            provider_ids: Some(serde_json::json!({"Imdb": "tt0944947"})),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[updated], 0).unwrap();
        let imdb_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM uniqueid WHERE media_type='episode' AND type='imdb'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(imdb_rows, 1);
        let (value, pointed): (String, String) = conn
            .query_row(
                "SELECT u.value, e.c20 FROM episode e JOIN uniqueid u ON u.uniqueid_id = CAST(e.c20 AS INTEGER)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(value, "tt0944947");
        let imdb_id: String = conn
            .query_row(
                "SELECT uniqueid_id FROM uniqueid WHERE media_type='episode' AND type='imdb'",
                [],
                |r| r.get::<_, i64>(0).map(|n| n.to_string()),
            )
            .unwrap();
        assert_eq!(pointed, imdb_id);
        let tvdb: String = conn
            .query_row(
                "SELECT value FROM uniqueid WHERE media_type='episode' AND type='tvdb'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tvdb, "555");
        let absent = JellyfinItem {
            id: "show".into(),
            name: "Show".into(),
            item_type: "Series".into(),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[absent], 0).unwrap();
        let still: String = conn
            .query_row(
                "SELECT value FROM uniqueid WHERE media_type='tvshow' AND type='imdb'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(still, "tt0944947");
    }

    #[test]
    fn series_without_ids_can_update_a_placeholder_show() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("placeholder.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let client = JellyfinClient::new(&Config::default()).unwrap();
        let season = JellyfinItem {
            id: "season".into(),
            name: "Season 1".into(),
            item_type: "Season".into(),
            series_id: Some("show".into()),
            series_name: Some("Show".into()),
            index_number: Some(1),
            ..Default::default()
        };
        let series = JellyfinItem {
            id: "show".into(),
            name: "Show".into(),
            item_type: "Series".into(),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[season, series], 0).unwrap();
        let guide: String = conn
            .query_row("SELECT c10 FROM tvshow WHERE c00='Show'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(guide, "{}");
    }

    #[test]
    fn same_title_series_merge_only_when_identity_agrees() {
        let temp = tempfile::tempdir().unwrap();
        let client = JellyfinClient::new(&Config::default()).unwrap();
        let series = |id: &str, name: &str, year: i32, tvdb: &str| JellyfinItem {
            id: id.into(),
            name: name.into(),
            item_type: "Series".into(),
            year: Some(year),
            premiered: Some(format!("{year}-01-01")),
            provider_ids: Some(serde_json::json!({"Tvdb": tvdb})),
            ..Default::default()
        };

        let db_path = temp.path().join("who.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        bulk_insert_items(
            &mut conn,
            &mut cache,
            &client,
            &[series("who-1963", "Doctor Who", 1963, "76107")],
            0,
        )
        .unwrap();
        let mut cache = FkCache::resume(&conn).unwrap();
        bulk_insert_items(
            &mut conn,
            &mut cache,
            &client,
            &[series("who-2005", "Doctor Who", 2005, "78804")],
            0,
        )
        .unwrap();
        let shows: i64 = conn
            .query_row("SELECT COUNT(*) FROM tvshow", [], |r| r.get(0))
            .unwrap();
        assert_eq!(shows, 2);

        let db_path = temp.path().join("merge.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        bulk_insert_items(
            &mut conn,
            &mut cache,
            &client,
            &[series("uhd", "Blackadder", 1983, "76107")],
            0,
        )
        .unwrap();
        let mut cache = FkCache::resume(&conn).unwrap();
        bulk_insert_items(
            &mut conn,
            &mut cache,
            &client,
            &[series("hd", "Blackadder", 1983, "76107")],
            0,
        )
        .unwrap();
        let merged: i64 = conn
            .query_row("SELECT COUNT(*) FROM tvshow", [], |r| r.get(0))
            .unwrap();
        assert_eq!(merged, 1);
        let mut cache = FkCache::resume(&conn).unwrap();
        bulk_insert_items(
            &mut conn,
            &mut cache,
            &client,
            &[series("other", "Blackadder", 1983, "99999")],
            0,
        )
        .unwrap();
        let split: i64 = conn
            .query_row("SELECT COUNT(*) FROM tvshow", [], |r| r.get(0))
            .unwrap();
        assert_eq!(split, 2);

        let who_path = temp.path().join("who.db");
        let mut who = rusqlite::Connection::open(&who_path).unwrap();
        let mut cache = FkCache::resume(&who).unwrap();
        bulk_insert_items(
            &mut who,
            &mut cache,
            &client,
            &[series("who-2005-again", "Doctor Who", 2005, "78804")],
            0,
        )
        .unwrap();
        let still_two: i64 = who
            .query_row(
                "SELECT COUNT(*) FROM tvshow WHERE c00='Doctor Who'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            still_two, 2,
            "a later 2005 copy must join the 2005 row, not the 1963 row"
        );
    }

    #[test]
    fn refresh_versions_preserves_primary_and_rewrites_filename() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("refresh.db");
        let map_path = temp.path().join("map.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let client = JellyfinClient::new(&Config::default()).unwrap();
        let source = |id: &str, bitrate: i64, height: i32, width: i32| MediaSource {
            id: id.into(),
            name: Some(id.into()),
            bitrate: Some(bitrate),
            media_streams: Some(vec![video(height, width, id)]),
            ..Default::default()
        };
        let movie = JellyfinItem {
            id: "movie".into(),
            name: "Movie".into(),
            item_type: "Movie".into(),
            media_sources: Some(vec![
                source("hd", 8_000_000, 1080, 1920),
                source("uhd", 40_000_000, 2160, 3840),
            ]),
            ..Default::default()
        };
        let bare = JellyfinItem {
            id: "ep".into(),
            name: "Ep".into(),
            item_type: "Episode".into(),
            series_id: Some("show2".into()),
            series_name: Some("Other".into()),
            parent_index: Some(1),
            index_number: Some(1),
            ..Default::default()
        };
        let series = JellyfinItem {
            id: "show2".into(),
            name: "Other".into(),
            item_type: "Series".into(),
            ..Default::default()
        };
        bulk_insert_items(
            &mut conn,
            &mut cache,
            &client,
            &[movie.clone(), series, bare],
            0,
        )
        .unwrap();
        conn.execute(
            "UPDATE files SET playCount=3 WHERE idFile=(SELECT idFile FROM movie)",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE files SET playCount=4 WHERE idFile=(SELECT idFile FROM episode)",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE files SET playCount=7 WHERE idFile<>(SELECT idFile FROM movie) AND strFilename LIKE '%source=%'",
            [],
        )
        .unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &cache.take_map(), "2026-01-01T00:00:00Z").unwrap();
        drop(conn);
        refresh_item_versions(&db_path, &map_path, &movie).unwrap();
        let kept: i64 = rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT playCount FROM files WHERE idFile<>(SELECT idFile FROM movie) AND strFilename LIKE '%source=%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, 7);

        let one = JellyfinItem {
            id: "movie".into(),
            name: "Movie".into(),
            item_type: "Movie".into(),
            media_sources: Some(vec![source("only", 10_000_000, 1080, 1920)]),
            ..Default::default()
        };
        refresh_item_versions(&db_path, &map_path, &one).unwrap();
        assert_eq!(
            MapDb::lookup_sibling(&map_path, "only").unwrap().as_deref(),
            Some("movie")
        );
        assert!(MapDb::lookup_sibling(&map_path, "hd").unwrap().is_none());
        assert!(MapDb::lookup_sibling(&map_path, "uhd").unwrap().is_none());
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let (filename, playcount, versions, details): (String, i64, i64, i64) = conn
            .query_row(
                "SELECT f.strFilename, f.playCount,
                        (SELECT COUNT(*) FROM videoversion WHERE media_type='movie'),
                        (SELECT COUNT(*) FROM streamdetails WHERE idFile=m.idFile)
                 FROM movie m JOIN files f ON f.idFile=m.idFile",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert!(!filename.contains("source="), "{filename}");
        assert_eq!(playcount, 3);
        assert_eq!(versions, 1);
        assert!(details > 0);
        let omitted = JellyfinItem {
            id: "movie".into(),
            name: "Movie".into(),
            item_type: "Movie".into(),
            media_sources: None,
            ..Default::default()
        };
        refresh_item_versions(&db_path, &map_path, &omitted).unwrap();
        assert_eq!(
            MapDb::lookup_sibling(&map_path, "only").unwrap().as_deref(),
            Some("movie"),
            "omitted media sources must keep existing aliases"
        );
        let again = JellyfinItem {
            id: "movie".into(),
            name: "Movie".into(),
            item_type: "Movie".into(),
            media_sources: Some(vec![
                source("hd", 8_000_000, 1080, 1920),
                source("uhd", 40_000_000, 2160, 3840),
            ]),
            ..Default::default()
        };
        refresh_item_versions(&db_path, &map_path, &again).unwrap();
        let gained: String = conn
            .query_row(
                "SELECT strFilename FROM files WHERE idFile=(SELECT idFile FROM movie)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(gained.contains("source=uhd"), "{gained}");

        let two = JellyfinItem {
            id: "ep".into(),
            name: "Ep".into(),
            item_type: "Episode".into(),
            media_sources: Some(vec![
                source("a", 5_000_000, 1080, 1920),
                source("b", 20_000_000, 2160, 3840),
            ]),
            ..Default::default()
        };
        refresh_item_versions(&db_path, &map_path, &two).unwrap();
        let ep_file: String = conn
            .query_row(
                "SELECT f.strFilename FROM episode e JOIN files f ON f.idFile=e.idFile",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(ep_file.contains("source=b"), "{ep_file}");
        let ep_versions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM videoversion WHERE media_type='episode'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ep_versions, 2);
        let ep_plays: i64 = conn
            .query_row(
                "SELECT playCount FROM files WHERE idFile=(SELECT idFile FROM episode)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ep_plays, 4);
        let ep_codec: String = conn
            .query_row(
                "SELECT strVideoCodec FROM streamdetails WHERE idFile=(SELECT idFile FROM episode) AND iStreamType=0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ep_codec, "b");

        let single = JellyfinItem {
            media_sources: Some(vec![source("a", 5_000_000, 1080, 1920)]),
            ..two
        };
        refresh_item_versions(&db_path, &map_path, &single).unwrap();
        let (primary_filename, play_count, source_files, versions): (String, i64, i64, i64) = conn
            .query_row(
                "SELECT f.strFilename, f.playCount,
                        (SELECT COUNT(*) FROM files WHERE strFilename LIKE '%id=ep&source=%'),
                        (SELECT COUNT(*) FROM videoversion WHERE media_type='episode')
                 FROM episode e JOIN files f ON f.idFile=e.idFile",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(primary_filename, "plugin://plugin.video.jellykodi/?mode=play&id=ep");
        assert_eq!(play_count, 4);
        assert_eq!(source_files, 0);
        assert_eq!(versions, 1);
    }

    #[test]
    fn delete_mapped_removes_episode_version_files() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("epdel.db");
        let map_path = temp.path().join("map.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let client = JellyfinClient::new(&Config::default()).unwrap();
        let series = JellyfinItem {
            id: "show".into(),
            name: "Show".into(),
            item_type: "Series".into(),
            ..Default::default()
        };
        let episode = JellyfinItem {
            id: "ep".into(),
            name: "Ep".into(),
            item_type: "Episode".into(),
            series_id: Some("show".into()),
            series_name: Some("Show".into()),
            parent_index: Some(1),
            index_number: Some(1),
            media_sources: Some(vec![
                MediaSource {
                    id: "a".into(),
                    bitrate: Some(1),
                    media_streams: Some(vec![video(1080, 1920, "h264")]),
                    ..Default::default()
                },
                MediaSource {
                    id: "b".into(),
                    bitrate: Some(2),
                    media_streams: Some(vec![video(2160, 3840, "hevc")]),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[series, episode], 0).unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &cache.take_map(), "2026-01-01T00:00:00Z").unwrap();
        drop(conn);
        delete_mapped(&db_path, &map_path, "ep").unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let episodes: i64 = conn
            .query_row("SELECT COUNT(*) FROM episode", [], |r| r.get(0))
            .unwrap();
        let files: i64 = conn
            .query_row("SELECT COUNT(*) FROM files WHERE idPath=2", [], |r| {
                r.get(0)
            })
            .unwrap();
        let versions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM videoversion WHERE media_type='episode'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(episodes, 0);
        assert_eq!(files, 0);
        assert_eq!(versions, 0);
    }

    #[test]
    fn swap_into_place_updates_live_reader_and_preserves_version_150() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let staging = temp.path().join("staging.db");
        let client = JellyfinClient::new(&Config::default()).unwrap();

        // Simulate Kodi 22 holding MyVideos150.db open with version=150 and an old movie.
        let mut old_conn = open_fresh_db(&target).unwrap();
        let mut old_cache = FkCache::init(&old_conn).unwrap();
        old_conn
            .execute("UPDATE version SET idVersion=150, iCompressCount=16", [])
            .unwrap();
        let old_movie = JellyfinItem {
            id: "old".into(),
            name: "Old Movie".into(),
            item_type: "Movie".into(),
            ..Default::default()
        };
        bulk_insert_items(&mut old_conn, &mut old_cache, &client, &[old_movie], 0).unwrap();
        finalize_staging_db(&mut old_conn).unwrap();
        drop(old_conn);

        let kodi_reader = Connection::open(&target).unwrap();
        let before: String = kodi_reader
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before, "Old Movie");

        // Build staging DB (starts at version=149) with a new movie + collection link.
        let mut stg_conn = open_fresh_db(&staging).unwrap();
        let mut stg_cache = FkCache::init(&stg_conn).unwrap();
        let new_movie = JellyfinItem {
            id: "new".into(),
            name: "New Movie".into(),
            item_type: "Movie".into(),
            ..Default::default()
        };
        let boxset = JellyfinItem {
            id: "set1".into(),
            name: "My Collection".into(),
            item_type: "BoxSet".into(),
            ..Default::default()
        };
        bulk_insert_items(
            &mut stg_conn,
            &mut stg_cache,
            &client,
            &[new_movie, boxset],
            0,
        )
        .unwrap();
        let movie_id = stg_cache.movie_id("new").unwrap();
        let (_, set_id) = stg_cache.boxset_pairs()[0];
        set_movie_collections(&mut stg_conn, &[(movie_id, set_id)]).unwrap();
        finalize_staging_db(&mut stg_conn).unwrap();
        drop(stg_conn);

        let live = swap_into_place(&staging, &target).unwrap();
        assert!(live, "expected in-place online backup to succeed");
        assert!(
            !staging.exists(),
            "staging file should be removed after backup"
        );
        assert!(target.with_extension("db.jellykodi.bak").exists());

        // Existing open Kodi reader must immediately see the new movie, collection, and version=150.
        let (after, linked_set): (String, i64) = kodi_reader
            .query_row("SELECT c00, idSet FROM movie LIMIT 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(after, "New Movie");
        assert_eq!(linked_set, set_id);
        let (ver, comp): (i64, i64) = kodi_reader
            .query_row(
                "SELECT idVersion, iCompressCount FROM version LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((ver, comp), (150, 16));

        // A second swap must replace `.bak` atomically without truncating an old `.bak` inode
        // that Kodi could still hold open after an earlier rename fallback.
        let bak_path = target.with_extension("db.jellykodi.bak");
        let old_bak_reader = Connection::open(&bak_path).unwrap();
        let old_bak_movie: String = old_bak_reader
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(old_bak_movie, "Old Movie");

        let staging2 = temp.path().join("staging2.db");
        let mut stg2 = open_fresh_db(&staging2).unwrap();
        let mut stg2_cache = FkCache::init(&stg2).unwrap();
        let third_movie = JellyfinItem {
            id: "third".into(),
            name: "Third Movie".into(),
            item_type: "Movie".into(),
            ..Default::default()
        };
        bulk_insert_items(&mut stg2, &mut stg2_cache, &client, &[third_movie], 0).unwrap();
        finalize_staging_db(&mut stg2).unwrap();
        drop(stg2);

        assert!(swap_into_place(&staging2, &target).unwrap());
        // Old open handle to previous `.bak` inode must remain intact (not truncated).
        let still_old_bak: String = old_bak_reader
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(still_old_bak, "Old Movie");
        // New `.bak` path on disk holds the previous live DB ("New Movie").
        let new_bak_movie: String = Connection::open(&bak_path)
            .unwrap()
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(new_bak_movie, "New Movie");
    }

    #[test]
    fn delta_insert_links_new_season_and_episode_to_existing_show_across_merged_series_ids() {
        let temp = tempfile::tempdir().unwrap();
        let videos = temp.path().join("MyVideos150.db");
        let map_path = temp.path().join("map.db");
        let client = JellyfinClient::new(&crate::config::Config::default()).unwrap();

        let mut conn = open_fresh_db(&videos).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let show = JellyfinItem {
            id: "show-uhd".into(),
            name: "Panchayat".into(),
            item_type: "Series".into(),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[show], 0).unwrap();
        finalize_staging_db(&mut conn).unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &cache.take_map(), "2026-01-01T00:00:00Z").unwrap();
        drop(conn);

        assert!(MapDb::get_meta(&map_path, "last_delta").unwrap().is_some());
        MapDb::set_meta(&map_path, "last_delta", "2026-12-05T10:00:00Z").unwrap();
        assert_eq!(
            MapDb::get_meta(&map_path, "last_delta").unwrap().as_deref(),
            Some("2026-12-05T10:00:00Z")
        );

        let s5 = JellyfinItem {
            id: "season-5".into(),
            name: "Season 5".into(),
            item_type: "Season".into(),
            series_id: Some("show-1080".into()),
            series_name: Some("Panchayat".into()),
            index_number: Some(5),
            ..Default::default()
        };
        let s5e2 = JellyfinItem {
            id: "ep-s5e2".into(),
            name: "Thetharai".into(),
            item_type: "Episode".into(),
            series_id: Some("show-1080".into()),
            series_name: Some("Panchayat".into()),
            season_id: Some("season-5".into()),
            parent_index: Some(5),
            index_number: Some(2),
            ..Default::default()
        };
        insert_live_items(&videos, &map_path, &client, &[s5, s5e2], 0).unwrap();

        let conn = Connection::open(&videos).unwrap();
        let show_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM tvshow", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            show_count, 1,
            "must reuse existing show instead of minting duplicate"
        );
        let (ep_show, ep_season, ep_num): (i64, String, String) = conn
            .query_row(
                "SELECT idShow, c12, c13 FROM episode WHERE c00='Thetharai'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(ep_show, 1);
        assert_eq!(ep_season, "5");
        assert_eq!(ep_num, "2");
    }

    #[test]
    fn apply_item_userdata_is_idempotent_across_replays() {
        let temp = tempfile::tempdir().unwrap();
        let videos = temp.path().join("MyVideos150.db");
        let map_path = temp.path().join("map.db");
        let client = JellyfinClient::new(&crate::config::Config::default()).unwrap();

        let mut conn = open_fresh_db(&videos).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let movie = JellyfinItem {
            id: "m1".into(),
            name: "Movie".into(),
            item_type: "Movie".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[movie], 0).unwrap();
        finalize_staging_db(&mut conn).unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &cache.take_map(), "2026-01-01T00:00:00Z").unwrap();
        drop(conn);

        let replayed = JellyfinItem {
            id: "m1".into(),
            name: "Movie".into(),
            item_type: "Movie".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            user_data: Some(crate::jellyfin::types::UserData {
                play_count: Some(1),
                played: true,
                position_ticks: Some(950 * 10_000_000),
                last_played: Some("2026-12-05T11:00:00Z".into()),
            }),
            ..Default::default()
        };

        apply_item_userdata(&videos, &map_path, "m1", &replayed).unwrap();
        apply_item_userdata(&videos, &map_path, "m1", &replayed).unwrap();

        let conn = Connection::open(&videos).unwrap();
        let play_count: Option<i64> = conn
            .query_row("SELECT playCount FROM files LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(play_count, Some(1), "replayed delta must not double-count");

        // Post-report IPC fallback (when get_item failed after reporting_stopped) must not increment to 2.
        apply_playback_without_increment(&videos, &map_path, "m1", 950.0, 1000.0).unwrap();
        let play_count_after_ipc: Option<i64> = conn
            .query_row("SELECT playCount FROM files LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(play_count_after_ipc, Some(1));

        // Intentional unwatch from Jellyfin clears playCount and bookmark when no local mutation intervened.
        let unwatched = JellyfinItem {
            id: "m1".into(),
            name: "Movie".into(),
            item_type: "Movie".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            user_data: Some(crate::jellyfin::types::UserData {
                play_count: Some(0),
                played: false,
                position_ticks: Some(0),
                last_played: None,
            }),
            ..Default::default()
        };
        apply_item_userdata(&videos, &map_path, "m1", &unwatched).unwrap();
        let play_count_unwatched: Option<i64> = conn
            .query_row("SELECT playCount FROM files LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(play_count_unwatched, None);
    }

    #[test]
    fn tvshows_path_enables_use_folder_names_on_init_and_resume() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("MyVideos150.db");
        let conn = open_fresh_db(&db_path).unwrap();

        let _cache = FkCache::init(&conn).unwrap();
        let fresh: Option<i64> = conn
            .query_row("SELECT useFolderNames FROM path WHERE idPath = 2", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(fresh, Some(1));

        // Simulate a legacy DB written before useFolderNames was set.
        conn.execute("UPDATE path SET useFolderNames = NULL WHERE idPath = 2", [])
            .unwrap();
        let _resumed = FkCache::resume(&conn).unwrap();
        let migrated: Option<i64> = conn
            .query_row("SELECT useFolderNames FROM path WHERE idPath = 2", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(migrated, Some(1));
    }

    #[test]
    fn rebuild_and_finalize_writes_map_siblings_and_marker_together() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let rows = vec![MapEntry {
            jellyfin_id: "jf1".into(),
            kind: "movie".into(),
            kodi_id: 7,
            file_id: 9,
        }];
        let siblings = vec![("alt".to_string(), "jf1".to_string())];

        MapDb::rebuild_and_finalize(
            &map_path,
            42,
            &rows,
            &siblings,
            true,
            "2026-01-01T00:00:00Z",
        )
        .unwrap();

        assert_eq!(MapDb::count(&map_path).unwrap(), 42);
        let mapped = MapDb::lookup(&map_path, "jf1").unwrap().unwrap();
        assert_eq!(mapped.kodi_id, 7);
        assert_eq!(mapped.file_id, 9);
        assert_eq!(
            MapDb::get_meta(&map_path, "sibling_map_v").unwrap(),
            Some("1".into())
        );
        assert_eq!(
            MapDb::get_meta(&map_path, "last_delta").unwrap(),
            Some("2026-01-01T00:00:00Z".into())
        );
        // Sibling table was written in the same transaction.
        let conn = Connection::open(&map_path).unwrap();
        let primary: String = conn
            .query_row(
                "SELECT primary_id FROM sibling_map WHERE sibling_id='alt'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(primary, "jf1");
    }

    #[test]
    fn rebuild_and_finalize_stamps_library_format_version() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let rows = vec![MapEntry {
            jellyfin_id: "jf1".into(),
            kind: "movie".into(),
            kodi_id: 7,
            file_id: 9,
        }];

        MapDb::rebuild_and_finalize(
            &map_path,
            1,
            &rows,
            &[],
            false,
            "2026-01-01T00:00:00Z",
        )
        .unwrap();

        assert_eq!(
            MapDb::get_meta_strict(&map_path, LIBRARY_FORMAT_VERSION_META_KEY).unwrap(),
            Some(LIBRARY_FORMAT_VERSION.to_string())
        );
    }

    #[test]
    fn stage_map_rebuild_preserves_live_version_on_failure() {
        let temp = tempfile::tempdir().unwrap();
        let live_path = temp.path().join("map.db");
        let staging_path = temp.path().join("map.db.staging");

        MapDb::set_meta(&live_path, LIBRARY_FORMAT_VERSION_META_KEY, "0").unwrap();

        let rows = vec![MapEntry {
            jellyfin_id: "jf1".into(),
            kind: "movie".into(),
            kodi_id: 7,
            file_id: 9,
        }];
        let plan = MapRebuildPlan {
            publication_id: "pub-1",
            count: 1,
            rows: &rows,
            siblings: &[],
            sibling_map_complete: false,
            delta_boundary: "2026-01-01T00:00:00Z",
            identity: None,
        };

        stage_map_rebuild(&live_path, &staging_path, &plan).unwrap();

        // New version is written only to staging; live stays at "0" until published.
        assert_eq!(
            MapDb::get_meta_strict(&staging_path, LIBRARY_FORMAT_VERSION_META_KEY).unwrap(),
            Some(LIBRARY_FORMAT_VERSION.to_string())
        );
        assert_eq!(
            MapDb::get_meta_strict(&live_path, LIBRARY_FORMAT_VERSION_META_KEY).unwrap(),
            Some("0".to_string())
        );
    }

    #[test]
    fn map_row_count_reflects_live_map_not_last_count_meta() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        assert_eq!(MapDb::map_row_count(&map_path).unwrap(), 0);
        let rows = vec![
            MapEntry {
                jellyfin_id: "a".into(),
                kind: "movie".into(),
                kodi_id: 1,
                file_id: 1,
            },
            MapEntry {
                jellyfin_id: "b".into(),
                kind: "episode".into(),
                kodi_id: 2,
                file_id: 2,
            },
        ];
        // last_count says 1000 (stale), but only two live rows exist.
        MapDb::rebuild_and_finalize(
            &map_path,
            1000,
            &rows,
            &[],
            false,
            "2026-01-01T00:00:00Z",
        )
        .unwrap();
        assert_eq!(MapDb::count(&map_path).unwrap(), 1000);
        assert_eq!(MapDb::map_row_count(&map_path).unwrap(), 2);
    }

    #[test]
    fn map_row_count_is_zero_for_absent_path() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("nope.db");
        assert_eq!(MapDb::map_row_count(&missing).unwrap(), 0);
    }

    #[test]
    fn map_row_count_is_zero_for_db_without_map_table() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("empty.db");
        rusqlite::Connection::open(&path).unwrap();
        assert_eq!(MapDb::map_row_count(&path).unwrap(), 0);
    }

    #[test]
    fn rebuild_from_pass_leaves_sibling_marker_unset_for_backfill() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        MapDb::set_meta(&map_path, "sibling_map_v", "1").unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &[], "2026-01-01T00:00:00Z").unwrap();
        assert_eq!(MapDb::get_meta(&map_path, "sibling_map_v").unwrap(), None);
    }

    #[test]
    fn insert_art_skips_missing_primary_and_backdrop_and_appends_tags() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("test_art.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let cfg = Config {
            server_url: "http://example.invalid:8096".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();

        let no_art_item = JellyfinItem {
            id: "no-art".into(),
            name: "No Art".into(),
            item_type: "Movie".into(),
            ..Default::default()
        };
        let with_art_item = JellyfinItem {
            id: "with-art".into(),
            name: "With Art".into(),
            item_type: "Movie".into(),
            image_tags: Some(serde_json::Map::from_iter([
                ("Primary".into(), serde_json::json!("p-tag")),
                ("Logo".into(), serde_json::json!("l-tag")),
            ])),
            backdrop_image_tags: Some(vec!["b-tag".into()]),
            ..Default::default()
        };

        let tx = conn.transaction().unwrap();
        insert_art(&tx, 1, "movie", &client, &no_art_item).unwrap();
        insert_art(&tx, 2, "movie", &client, &with_art_item).unwrap();
        tx.commit().unwrap();

        let no_art_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM art WHERE media_id=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(no_art_count, 0);

        let mut stmt = conn
            .prepare("SELECT type, url FROM art WHERE media_id=2 ORDER BY type")
            .unwrap();
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                (
                    "clearlogo".into(),
                    "http://example.invalid:8096/Items/with-art/Images/Logo?maxWidth=800&quality=90&tag=l-tag".into()
                ),
                (
                    "fanart".into(),
                    "http://example.invalid:8096/Items/with-art/Images/Backdrop?maxWidth=1920&quality=90&tag=b-tag".into()
                ),
                (
                    "poster".into(),
                    "http://example.invalid:8096/Items/with-art/Images/Primary?maxWidth=720&quality=90&tag=p-tag".into()
                ),
                (
                    "thumb".into(),
                    "http://example.invalid:8096/Items/with-art/Images/Primary?maxWidth=720&quality=90&tag=p-tag".into()
                ),
            ]
        );
    }

    #[test]
    fn insert_episode_sets_source_on_multiversion_default() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("test_ep_mv.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let cfg = Config::default();
        let client = JellyfinClient::new(&cfg).unwrap();

        let show = JellyfinItem {
            id: "show-1".into(),
            name: "Show".into(),
            item_type: "Series".into(),
            ..Default::default()
        };
        let season = JellyfinItem {
            id: "season-1".into(),
            name: "Season 1".into(),
            item_type: "Season".into(),
            series_id: Some("show-1".into()),
            index_number: Some(1),
            ..Default::default()
        };
        let ep = JellyfinItem {
            id: "ep-mv".into(),
            name: "Pilot".into(),
            item_type: "Episode".into(),
            series_id: Some("show-1".into()),
            season_id: Some("season-1".into()),
            parent_index: Some(1),
            index_number: Some(1),
            media_sources: Some(vec![
                MediaSource {
                    id: "src-1080".into(),
                    path: Some("/media/ep.1080p.mkv".into()),
                    container: Some("mkv".into()),
                    size: Some(1_000_000),
                    bitrate: Some(5_000_000),
                    name: Some("1080p".into()),
                    supports_direct_play: true,
                    supports_direct_stream: true,
                    direct_stream_url: None,
                    transcoding_url: None,
                    default_audio_stream_index: None,
                    default_subtitle_stream_index: None,
                    media_streams: Some(vec![MediaStream {
                        stream_type: "Video".into(),
                        width: Some(1920),
                        height: Some(1080),
                        codec: Some("h264".into()),
                        ..Default::default()
                    }]),
                },
                MediaSource {
                    id: "src-4k".into(),
                    path: Some("/media/ep.2160p.mkv".into()),
                    container: Some("mkv".into()),
                    size: Some(4_000_000),
                    bitrate: Some(20_000_000),
                    name: Some("4K".into()),
                    supports_direct_play: true,
                    supports_direct_stream: true,
                    direct_stream_url: None,
                    transcoding_url: None,
                    default_audio_stream_index: None,
                    default_subtitle_stream_index: None,
                    media_streams: Some(vec![MediaStream {
                        stream_type: "Video".into(),
                        width: Some(3840),
                        height: Some(2160),
                        codec: Some("hevc".into()),
                        ..Default::default()
                    }]),
                },
            ]),
            ..Default::default()
        };

        bulk_insert_items(&mut conn, &mut cache, &client, &[show, season, ep], 0).unwrap();

        let filename: String = conn
            .query_row(
                "SELECT f.strFilename FROM episode e JOIN files f ON f.idFile = e.idFile WHERE e.c00 = 'Pilot'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            filename,
            "plugin://plugin.video.jellykodi/?mode=play&id=ep-mv&source=src-4k"
        );
    }

    fn create_minimal_kodi21_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE version (idVersion integer, iCompressCount integer);
             INSERT INTO version (idVersion, iCompressCount) VALUES (131, 0);
             CREATE TABLE path (idPath integer primary key, strPath text, strContent text, strScraper text, useFolderNames bool);
             CREATE TABLE files (idFile integer primary key, idPath integer, strFilename text, playCount integer, lastPlayed text, dateAdded text);
             CREATE TABLE movie (idMovie integer primary key, idFile integer, c00 text, c01 text, c02 text, c03 text, c04 text, c05 text, c06 text, c07 text, c08 text, c09 text, c10 text, c11 text, c12 text, c13 text, c14 text, c15 text, c16 text, c17 text, c18 text, c19 text, c20 text, c21 text, c22 text, c23 text, idSet integer, userrating integer);
             CREATE TABLE tvshow (idShow integer primary key, c00 text, c01 text, c02 text, c03 text, c04 text, c05 text, c06 text, c07 text, c08 text, c09 text, c10 text, c11 text, c12 text, c13 text, c14 text, c15 text, c16 text, c17 text, c18 text, c19 text, c20 text, c21 text, c22 text, c23 text, userrating INTEGER, duration INTEGER);
             CREATE TABLE tvshowlinkpath (idShow integer, idPath integer);
             CREATE TABLE seasons (idSeason integer primary key, idShow integer, season integer, name text, userrating integer);
             CREATE TABLE episode (idEpisode integer primary key, idFile integer, c00 text, c01 text, c02 text, c03 text, c04 text, c05 text, c06 text, c07 text, c08 text, c09 text, c10 text, c11 text, c12 text, c13 text, c14 text, c15 text, c16 text, c17 text, c18 text, c19 text, c20 text, c21 text, c22 text, c23 text, idShow integer, userrating integer, idSeason integer);
             CREATE TABLE videoversiontype (id INTEGER PRIMARY KEY, name TEXT, owner INTEGER, itemType INTEGER);
             CREATE TABLE videoversion (idFile INTEGER PRIMARY KEY, idMedia INTEGER, media_type TEXT, itemType INTEGER, idType INTEGER);
             CREATE TABLE rating (rating_id INTEGER PRIMARY KEY, media_id INTEGER, media_type TEXT, rating_type TEXT, rating FLOAT, votes INT);
             CREATE TABLE uniqueid (uniqueid_id INTEGER PRIMARY KEY, media_id INTEGER, media_type TEXT, value TEXT, type TEXT);
             CREATE TABLE art (art_id INTEGER PRIMARY KEY, media_id INTEGER, media_type TEXT, type TEXT, url TEXT);
             CREATE TABLE actor (actor_id INTEGER PRIMARY KEY, name TEXT, art_urls TEXT);
             CREATE TABLE actor_link (actor_id INT, media_id INT, media_type TEXT, role TEXT, cast_order INT);
             CREATE TABLE director_link (actor_id INT, media_id INT, media_type TEXT);
             CREATE TABLE writer_link (actor_id INT, media_id INT, media_type TEXT);
             CREATE TABLE genre (genre_id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE genre_link (genre_id INT, media_id INT, media_type TEXT);
             CREATE TABLE studio (studio_id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE studio_link (studio_id INT, media_id INT, media_type TEXT);
             CREATE TABLE tag (tag_id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE tag_link (tag_id INT, media_id INT, media_type TEXT);
             CREATE TABLE country (country_id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE country_link (country_id INT, media_id INT, media_type TEXT);
             CREATE TABLE streamdetails (idFile integer, iStreamType integer, strVideoCodec text, fVideoAspect float, iVideoWidth integer, iVideoHeight integer, strAudioCodec text, iAudioChannels integer, strAudioLanguage text, strSubtitleLanguage text, iVideoDuration integer, strStereoMode text, strVideoLanguage text, strHdrType text, strHdrDetail text);
             CREATE TABLE bookmark (idBookmark integer primary key, idFile integer, timeInSeconds double, totalTimeInSeconds double, thumbNailImage text, player text, playerState text, type integer);
             CREATE TABLE sets (idSet integer primary key, strSet text, strOverview text, strOriginalName text);",
        )
        .unwrap();
    }

    #[test]
    fn staging_from_kodi21_target_preserves_version_131_and_omits_piers_columns() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos131.db");
        let staging = temp.path().join("MyVideos131_jellykodi_staging.db");
        let client = JellyfinClient::new(&Config::default()).unwrap();
        create_minimal_kodi21_db(&target);

        let (mut conn, caps) = open_staging_db(&staging, Some(&target)).unwrap();
        assert_eq!(caps.version, 131);
        assert!(!caps.has_tvshow_tagline);
        assert!(!caps.has_movie_premiered);
        assert!(!caps.has_seasons_plot);
        assert_eq!(caps.video_asset_type_version, 0);

        let mut cache = FkCache::init(&conn).unwrap();
        let movie = JellyfinItem {
            id: "m131".into(),
            name: "Kodi21 Movie".into(),
            item_type: "Movie".into(),
            premiered: Some("2024-05-01".into()),
            ..Default::default()
        };
        let show = JellyfinItem {
            id: "s131".into(),
            name: "Kodi21 Show".into(),
            item_type: "Series".into(),
            taglines: Some(vec!["Omega tagline".into()]),
            ..Default::default()
        };
        let season = JellyfinItem {
            id: "sn131".into(),
            name: "Season 1".into(),
            item_type: "Season".into(),
            series_id: Some("s131".into()),
            index_number: Some(1),
            ..Default::default()
        };
        let tx = conn.transaction().unwrap();
        insert_movie(&tx, &mut cache, &client, &movie, 0).unwrap();
        insert_series(&tx, &mut cache, &client, &show, 0).unwrap();
        insert_series(&tx, &mut cache, &client, &show, 0).unwrap();
        insert_season(&tx, &mut cache, &client, &season).unwrap();
        tx.commit().unwrap();

        let ver: i64 = conn
            .query_row("SELECT idVersion FROM version LIMIT 1", [], |r| r.get(0))
            .unwrap();
        let vt_item_type: i64 = conn
            .query_row(
                "SELECT itemType FROM videoversiontype WHERE id=?1",
                params![VIDEO_VERSION_ID_DEFAULT],
                |r| r.get(0),
            )
            .unwrap();
        let vv_item_type: i64 = conn
            .query_row(
                "SELECT itemType FROM videoversion WHERE media_type='movie' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ver, 131);
        assert_eq!(vt_item_type, 0);
        assert_eq!(vv_item_type, 0);
    }

    #[test]
    fn insert_season_writes_plot_when_schema_supports_it() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("season_plot.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        assert!(inspect_schema_caps(&conn).unwrap().has_seasons_plot);
        let mut cache = FkCache::init(&conn).unwrap();
        let client = JellyfinClient::new(&Config::default()).unwrap();
        let season = JellyfinItem {
            id: "sn-plot".into(),
            name: "Season 1".into(),
            item_type: "Season".into(),
            series_id: Some("show-plot".into()),
            series_name: Some("Show Plot".into()),
            index_number: Some(1),
            overview: Some("Season overview".into()),
            ..Default::default()
        };
        let tx = conn.transaction().unwrap();
        insert_season(&tx, &mut cache, &client, &season).unwrap();
        tx.commit().unwrap();
        let plot: String = conn
            .query_row(
                "SELECT plot FROM seasons WHERE name='Season 1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(plot, "Season overview");
    }

    #[test]
    fn staging_from_kodi22_150_target_preserves_version_150_and_item_type_1() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let staging = temp.path().join("MyVideos150_jellykodi_staging.db");
        let target_conn = open_fresh_db(&target).unwrap();
        target_conn
            .execute("UPDATE version SET idVersion=150, iCompressCount=7", [])
            .unwrap();
        drop(target_conn);

        let (conn, caps) = open_staging_db(&staging, Some(&target)).unwrap();
        assert_eq!(caps.version, 150);
        assert!(caps.has_tvshow_tagline);
        assert!(caps.has_movie_premiered);
        assert!(caps.has_seasons_plot);
        assert_eq!(caps.video_asset_type_version, 1);

        let _cache = FkCache::init(&conn).unwrap();
        let (ver, comp): (i64, i64) = conn
            .query_row(
                "SELECT idVersion, iCompressCount FROM version LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let vt_item_type: i64 = conn
            .query_row(
                "SELECT itemType FROM videoversiontype WHERE id=?1",
                params![VIDEO_VERSION_ID_DEFAULT],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!((ver, comp), (150, 7));
        assert_eq!(vt_item_type, 1);
    }

    #[test]
    fn swap_into_place_refuses_overwrite_if_backup_fails() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let staging = temp.path().join("staging.db");
        let bak = target.with_extension("db.jellykodi.bak");

        let mut old_conn = open_fresh_db(&target).unwrap();
        old_conn
            .execute("UPDATE path SET strPath='keep-me' WHERE idPath=1", [])
            .unwrap();
        old_conn
            .execute(
                "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Original')",
                [],
            )
            .unwrap();
        finalize_staging_db(&mut old_conn).unwrap();
        drop(old_conn);

        let mut stg_conn = open_fresh_db(&staging).unwrap();
        stg_conn
            .execute(
                "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Replacement')",
                [],
            )
            .unwrap();
        finalize_staging_db(&mut stg_conn).unwrap();
        drop(stg_conn);

        // Make `.bak` a non-empty directory so snapshot_to_backup rename fails.
        std::fs::create_dir_all(&bak).unwrap();
        std::fs::write(bak.join("blocker"), b"x").unwrap();

        let res = swap_into_place(&staging, &target);
        let err = res.expect_err("expected swap_into_place to fail when backup fails");
        assert!(
            !err.needs_restart(),
            "pre-swap refusal must not require a Kodi restart"
        );
        let title: String = Connection::open(&target)
            .unwrap()
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Original");
    }

    #[test]
    fn identity_swap_backup_preserves_default_bak_on_success_and_failure() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let staging = temp.path().join("staging.db");
        let default_bak = swap_backup_path(&target, false);
        let identity_bak = swap_backup_path(&target, true);
        assert_ne!(default_bak, identity_bak);

        let mut old_conn = open_fresh_db(&target).unwrap();
        old_conn
            .execute(
                "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Original')",
                [],
            )
            .unwrap();
        finalize_staging_db(&mut old_conn).unwrap();
        drop(old_conn);
        std::fs::write(&default_bak, b"older-user-recovery-point").unwrap();

        // Failure while writing the identity-specific snapshot must not touch `.jellykodi.bak`.
        let mut stg_fail = open_fresh_db(&temp.path().join("stg_fail.db")).unwrap();
        stg_fail
            .execute(
                "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Replacement')",
                [],
            )
            .unwrap();
        finalize_staging_db(&mut stg_fail).unwrap();
        drop(stg_fail);
        std::fs::create_dir_all(&identity_bak).unwrap();
        std::fs::write(identity_bak.join("blocker"), b"x").unwrap();
        let failed_staging = temp.path().join("stg_fail.db");
        assert!(
            swap_into_place_with_backup(&failed_staging, &target, Some(&identity_bak)).is_err()
        );
        assert_eq!(
            std::fs::read(&default_bak).unwrap(),
            b"older-user-recovery-point"
        );

        // Success snapshot goes to the distinct path; the default `.bak` stays intact.
        std::fs::remove_dir_all(&identity_bak).unwrap();
        let mut stg_conn = open_fresh_db(&staging).unwrap();
        stg_conn
            .execute(
                "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Replacement')",
                [],
            )
            .unwrap();
        finalize_staging_db(&mut stg_conn).unwrap();
        drop(stg_conn);
        assert!(swap_into_place_with_backup(&staging, &target, Some(&identity_bak)).unwrap());
        assert_eq!(
            std::fs::read(&default_bak).unwrap(),
            b"older-user-recovery-point"
        );
        let backed_up: String = Connection::open(&identity_bak)
            .unwrap()
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(backed_up, "Original");
    }

    #[test]
    fn replacement_failure_leaves_live_database_at_original_path() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        std::fs::write(&target, b"live-database").unwrap();
        let missing = temp.path().join("missing-staging.db");
        let err = copy_replace_atomic(&missing, &target).unwrap_err();
        assert!(err.to_string().contains("io") || !err.to_string().is_empty());
        assert_eq!(std::fs::read(&target).unwrap(), b"live-database");
        let leftover: Vec<_> = std::fs::read_dir(temp.path())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.contains(".tmp."))
            })
            .collect();
        assert!(leftover.is_empty(), "temp replacement file left behind");
    }

    #[test]
    fn staged_map_rebuild_publishes_atomically_and_preserves_live_on_failure() {
        let temp = tempfile::tempdir().unwrap();
        let live = temp.path().join("jellykodi_map.db");
        let identity = LibraryIdentity {
            server_id: "srv-old".into(),
            user_id: "u1".into(),
            server_url: "https://old.test".into(),
        };
        let old_rows = vec![MapEntry {
            jellyfin_id: "old".into(),
            kind: "movie".into(),
            kodi_id: 1,
            file_id: 1,
        }];
        MapDb::rebuild_and_finalize_with_identity(
            &live,
            1,
            &old_rows,
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &identity,
        )
        .unwrap();

        let staging = temp.path().join("map.staging.db");
        let new_identity = LibraryIdentity {
            server_id: "srv-new".into(),
            user_id: "u2".into(),
            server_url: "https://new.test".into(),
        };
        let new_rows = vec![MapEntry {
            jellyfin_id: "new".into(),
            kind: "movie".into(),
            kodi_id: 2,
            file_id: 2,
        }];
        stage_map_rebuild(
            &live,
            &staging,
            &MapRebuildPlan {
                publication_id: "pub-test",
                count: 1,
                rows: &new_rows,
                siblings: &[],
                sibling_map_complete: false,
                delta_boundary: "2026-02-01T00:00:00Z",
                identity: Some(&new_identity),
            },
        )
        .unwrap();
        assert!(MapDb::lookup(&live, "old").unwrap().is_some());
        assert!(MapDb::lookup(&live, "new").unwrap().is_none());
        assert_eq!(
            MapDb::library_identity(&live).unwrap(),
            Some(identity.clone())
        );

        // Missing staging fails without disturbing the live map.
        let missing = temp.path().join("missing-map.db");
        assert!(publish_staged_file(&missing, &live).is_err());
        assert!(MapDb::lookup(&live, "old").unwrap().is_some());

        MapDb::set_meta(&live, "force_rebuild", "1").unwrap();
        publish_staged_file(&staging, &live).unwrap();
        assert!(MapDb::lookup(&live, "old").unwrap().is_none());
        assert!(MapDb::lookup(&live, "new").unwrap().is_some());
        assert_eq!(
            MapDb::library_identity(&live).unwrap(),
            Some(new_identity)
        );
        assert_eq!(
            MapDb::get_meta(&live, "publication_id").unwrap().as_deref(),
            Some("pub-test")
        );
        assert_eq!(
            MapDb::get_meta(&live, "force_rebuild").unwrap().as_deref(),
            Some("1"),
            "a rebuild request made before publication must survive the map swap"
        );
    }

    #[test]
    fn publish_defers_when_force_rebuild_marker_read_fails() {
        let temp = tempfile::tempdir().unwrap();
        let live = temp.path().join("jellykodi_map.db");
        let staging = temp.path().join("map-staging.db");
        let writer = Connection::open(&live).unwrap();
        writer
            .execute_batch("CREATE TABLE meta (k TEXT);")
            .unwrap();
        drop(writer);
        std::fs::write(&staging, b"replacement-map").unwrap();

        let err = publish_staged_file(&staging, &live).unwrap_err();
        assert!(
            err.to_string().contains("no such column"),
            "expected strict marker read error, got: {err}"
        );
        assert!(staging.exists(), "staging must stay intact on deferral");
        let conn = Connection::open(&live).unwrap();
        let meta_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='meta'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(meta_tables, 1);
        let map_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='map'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(map_tables, 0, "the live map must not be replaced");
    }

    #[test]
    fn clear_video_database_rows_keeps_version_row() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("MyVideos150.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE version (idVersion INTEGER PRIMARY KEY, iMajorVersion INTEGER);
             INSERT INTO version VALUES (150, 12);
             CREATE TABLE movie (idMovie INTEGER PRIMARY KEY);
             INSERT INTO movie VALUES (1);
             CREATE TABLE files (idFile INTEGER PRIMARY KEY);
             INSERT INTO files VALUES (1);",
        )
        .unwrap();
        drop(conn);
        clear_video_database_rows(&db).unwrap();
        let conn = Connection::open(&db).unwrap();
        let movies: i64 = conn
            .query_row("SELECT COUNT(*) FROM movie", [], |row| row.get(0))
            .unwrap();
        let files: i64 = conn
            .query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))
            .unwrap();
        let versions: i64 = conn
            .query_row("SELECT COUNT(*) FROM version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(movies, 0);
        assert_eq!(files, 0);
        assert_eq!(versions, 1, "the schema version row must be preserved");
    }

    #[test]
    fn delete_mapped_tvshow_cascades_episodes_and_files() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("MyVideos150.db");
        let map_path = temp.path().join("jellykodi_map.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let client = JellyfinClient::new(&Config::default()).unwrap();

        let series = JellyfinItem {
            id: "show-1".into(),
            name: "Cascade Show".into(),
            item_type: "Series".into(),
            ..Default::default()
        };
        let season = JellyfinItem {
            id: "season-1".into(),
            name: "Season 1".into(),
            item_type: "Season".into(),
            series_id: Some("show-1".into()),
            index_number: Some(1),
            ..Default::default()
        };
        let episode = JellyfinItem {
            id: "ep-1".into(),
            name: "Pilot".into(),
            item_type: "Episode".into(),
            series_id: Some("show-1".into()),
            season_id: Some("season-1".into()),
            parent_index: Some(1),
            index_number: Some(1),
            runtime_ticks: Some(3600 * 10_000_000),
            user_data: Some(crate::jellyfin::types::UserData {
                played: false,
                play_count: Some(0),
                position_ticks: Some(600 * 10_000_000),
                last_played: None,
            }),
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                index: 0,
                language: Some("eng".into()),
                codec: Some("h264".into()),
                is_external: false,
                is_text_subtitle: false,
                supports_external_stream: false,
                delivery_url: None,
                is_default: true,
                is_forced: false,
                width: Some(1920),
                height: Some(1080),
                channels: None,
                aspect_ratio: Some("16:9".into()),
                profile: None,
                video_range_type: Some("SDR".into()),
                dv_profile: None,
            }]),
            ..Default::default()
        };
        bulk_insert_items(
            &mut conn,
            &mut cache,
            &client,
            &[series, season, episode],
            0,
        )
        .unwrap();
        finalize_staging_db(&mut conn).unwrap();
        drop(conn);
        MapDb::rebuild_from_pass(&map_path, 3, &cache.take_map(), "2026-12-01T00:00:00Z").unwrap();

        delete_mapped(&db_path, &map_path, "show-1").unwrap();

        let check = Connection::open(&db_path).unwrap();
        for table in [
            "tvshow",
            "seasons",
            "episode",
            "files",
            "streamdetails",
            "bookmark",
        ] {
            let count: i64 = check
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0, "expected 0 rows in {table} after deleting tvshow");
        }
    }

    #[test]
    fn delete_mapped_set_clears_movie_idset() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("MyVideos150.db");
        let map_path = temp.path().join("jellykodi_map.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let client = JellyfinClient::new(&Config::default()).unwrap();

        let movie = JellyfinItem {
            id: "m-set".into(),
            name: "Set Movie".into(),
            item_type: "Movie".into(),
            ..Default::default()
        };
        let boxset = JellyfinItem {
            id: "set-del".into(),
            name: "Delete Me Set".into(),
            item_type: "BoxSet".into(),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[movie, boxset], 0).unwrap();
        let movie_id = cache.movie_id("m-set").unwrap();
        let (_, set_id) = cache.boxset_pairs()[0];
        set_movie_collections(&mut conn, &[(movie_id, set_id)]).unwrap();
        finalize_staging_db(&mut conn).unwrap();
        drop(conn);
        MapDb::rebuild_from_pass(&map_path, 2, &cache.take_map(), "2026-12-01T00:00:00Z").unwrap();

        delete_mapped(&db_path, &map_path, "set-del").unwrap();

        let check = Connection::open(&db_path).unwrap();
        let id_set: Option<i64> = check
            .query_row("SELECT idSet FROM movie WHERE idMovie=?1", params![movie_id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(id_set, None, "expected movie.idSet to be NULL after deleting set");
        let set_count: i64 = check
            .query_row("SELECT COUNT(*) FROM sets", [], |r| r.get(0))
            .unwrap();
        assert_eq!(set_count, 0);
    }

    #[test]
    fn ensure_custom_version_type_resolves_hash_collision() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("MyVideos150.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let _cache = FkCache::init(&conn).unwrap();

        let label = "Director's Cut 4K";
        let colliding_id = version_type_id_for_label(label);
        conn.execute(
            "INSERT INTO videoversiontype (id, name, owner, itemType) VALUES (?1, 'Other Label', 0, 1)",
            params![colliding_id],
        )
        .unwrap();

        let tx = conn.transaction().unwrap();
        let assigned_id = ensure_custom_version_type(&tx, label, 1).unwrap();
        tx.commit().unwrap();

        assert_ne!(
            assigned_id, colliding_id,
            "collision must linear-probe to a free id"
        );
        let stored_name: String = conn
            .query_row(
                "SELECT name FROM videoversiontype WHERE id=?1",
                params![assigned_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored_name, label);
        let original_name: String = conn
            .query_row(
                "SELECT name FROM videoversiontype WHERE id=?1",
                params![colliding_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(original_name, "Other Label");
    }

    #[test]
    fn update_mapped_item_refreshes_metadata_without_losing_playstate() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("MyVideos150.db");
        let map_path = temp.path().join("jellykodi_map.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let client = JellyfinClient::new(&Config::default()).unwrap();

        let initial = JellyfinItem {
            id: "m-upd".into(),
            name: "Original Title".into(),
            item_type: "Movie".into(),
            overview: Some("Original plot".into()),
            taglines: Some(vec!["Original tagline".into()]),
            genres: Some(vec!["Action".into()]),
            runtime_ticks: Some(5400 * 10_000_000),
            user_data: Some(crate::jellyfin::types::UserData {
                played: true,
                play_count: Some(1),
                position_ticks: Some(900 * 10_000_000),
                last_played: Some("2026-12-01T12:00:00Z".into()),
            }),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[initial], 0).unwrap();
        let movie_id = cache.movie_id("m-upd").unwrap();
        conn.execute(
            "UPDATE movie SET idSet=7 WHERE idMovie=?1",
            params![movie_id],
        )
        .unwrap();
        finalize_staging_db(&mut conn).unwrap();
        drop(conn);
        MapDb::rebuild_from_pass(&map_path, 1, &cache.take_map(), "2026-12-01T00:00:00Z").unwrap();

        let updated = JellyfinItem {
            id: "m-upd".into(),
            name: "Updated Title".into(),
            item_type: "Movie".into(),
            overview: Some("Updated plot".into()),
            taglines: Some(vec!["Updated tagline".into()]),
            genres: Some(vec!["Sci-Fi".into()]),
            runtime_ticks: Some(5400 * 10_000_000),
            ..Default::default()
        };
        update_mapped_item(&db_path, &map_path, &client, &updated, 5).unwrap();

        let check = Connection::open(&db_path).unwrap();
        let (title, plot, tagline, genres, id_set, id_file): (
            String,
            String,
            String,
            String,
            Option<i64>,
            i64,
        ) = check
            .query_row(
                "SELECT c00, c01, c03, c14, idSet, idFile FROM movie WHERE idMovie=?1",
                params![movie_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(title, "Updated Title");
        assert_eq!(plot, "Updated plot");
        assert_eq!(tagline, "Updated tagline");
        assert_eq!(genres, "Sci-Fi");
        assert_eq!(id_set, Some(7));

        let play_count: Option<i64> = check
            .query_row(
                "SELECT playCount FROM files WHERE idFile=?1",
                params![id_file],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(play_count, Some(1));
        let bm_secs: f64 = check
            .query_row(
                "SELECT timeInSeconds FROM bookmark WHERE idFile=?1 AND type=1",
                params![id_file],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bm_secs, 900.0);
    }

    #[test]
    fn delete_mapped_tvshow_preserves_shared_show_and_children() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("MyVideos150.db");
        let map_path = temp.path().join("jellykodi_map.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let client = JellyfinClient::new(&Config::default()).unwrap();

        let series = |id: &str| JellyfinItem {
            id: id.into(),
            name: "Shared Show".into(),
            item_type: "Series".into(),
            premiered: Some("2020-01-01".into()),
            year: Some(2020),
            ..Default::default()
        };
        let season = JellyfinItem {
            id: "season-a".into(),
            name: "Season 1".into(),
            item_type: "Season".into(),
            series_id: Some("show-a".into()),
            index_number: Some(1),
            ..Default::default()
        };
        let episode = JellyfinItem {
            id: "ep-a".into(),
            name: "Pilot".into(),
            item_type: "Episode".into(),
            series_id: Some("show-a".into()),
            season_id: Some("season-a".into()),
            parent_index: Some(1),
            index_number: Some(1),
            runtime_ticks: Some(3600 * 10_000_000),
            user_data: Some(crate::jellyfin::types::UserData {
                played: false,
                play_count: Some(0),
                position_ticks: Some(600 * 10_000_000),
                last_played: None,
            }),
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                index: 0,
                codec: Some("h264".into()),
                width: Some(1920),
                height: Some(1080),
                ..Default::default()
            }]),
            ..Default::default()
        };
        bulk_insert_items(
            &mut conn,
            &mut cache,
            &client,
            &[series("show-a"), series("show-b"), season, episode],
            0,
        )
        .unwrap();
        let map_rows = cache.take_map();
        let show_ids: Vec<i64> = map_rows
            .iter()
            .filter(|r| r.kind == "tvshow")
            .map(|r| r.kodi_id)
            .collect();
        assert_eq!(show_ids.len(), 2, "both series ids map to one show");
        assert_eq!(show_ids[0], show_ids[1]);
        finalize_staging_db(&mut conn).unwrap();
        drop(conn);
        MapDb::rebuild_from_pass(&map_path, 4, &map_rows, "2026-12-01T00:00:00Z").unwrap();

        delete_mapped(&db_path, &map_path, "show-a").unwrap();

        assert!(MapDb::lookup(&map_path, "show-a").unwrap().is_none());
        let surviving = MapDb::lookup(&map_path, "show-b")
            .unwrap()
            .expect("other tvshow mapping must survive");
        assert_eq!(surviving.kind, "tvshow");
        assert_eq!(surviving.kodi_id, show_ids[0]);
        let check = Connection::open(&db_path).unwrap();
        for (table, expected) in [("tvshow", 1i64), ("episode", 1), ("files", 1), ("bookmark", 1)] {
            let count: i64 = check
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, expected, "shared show rows in {table}");
        }
    }

    #[test]
    fn finish_delete_mapping_removes_pending_child_mappings() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("jellykodi_map.db");
        let rows = [
            MapEntry {
                jellyfin_id: "show-1".into(),
                kind: "tvshow".into(),
                kodi_id: 10,
                file_id: 0,
            },
            MapEntry {
                jellyfin_id: "season-1".into(),
                kind: "season".into(),
                kodi_id: 20,
                file_id: 0,
            },
            MapEntry {
                jellyfin_id: "ep-1".into(),
                kind: "episode".into(),
                kodi_id: 30,
                file_id: 1,
            },
            MapEntry {
                jellyfin_id: "show-keep".into(),
                kind: "tvshow".into(),
                kodi_id: 11,
                file_id: 0,
            },
        ];
        MapDb::rebuild_from_pass(&map_path, 4, &rows, "2026-12-01T00:00:00Z").unwrap();
        MapDb::record_pending_cleanup(
            &map_path,
            "show-1",
            &[("episode".into(), 30), ("season".into(), 20)],
        )
        .unwrap();

        MapDb::finish_delete_mapping(&map_path, "show-1", &[]).unwrap();

        assert!(MapDb::lookup(&map_path, "show-1").unwrap().is_none());
        assert!(MapDb::lookup(&map_path, "season-1").unwrap().is_none());
        assert!(MapDb::lookup(&map_path, "ep-1").unwrap().is_none());
        assert!(MapDb::lookup(&map_path, "show-keep").unwrap().is_some());
        assert!(MapDb::pending_cleanup(&map_path, "show-1").unwrap().is_empty());
    }

    #[test]
    fn update_mapped_items_recreates_tags_deleted_by_clear_links() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("MyVideos150.db");
        let map_path = temp.path().join("jellykodi_map.db");
        let mut conn = open_fresh_db(&db_path).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let client = JellyfinClient::new(&Config::default()).unwrap();

        let first = JellyfinItem {
            id: "m-tag-1".into(),
            name: "First".into(),
            item_type: "Movie".into(),
            tags: Some(vec!["shared-tag".into()]),
            ..Default::default()
        };
        let second = JellyfinItem {
            id: "m-tag-2".into(),
            name: "Second".into(),
            item_type: "Movie".into(),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[first, second], 0).unwrap();
        let second_id = cache.movie_id("m-tag-2").unwrap();
        finalize_staging_db(&mut conn).unwrap();
        drop(conn);
        MapDb::rebuild_from_pass(
            &map_path,
            2,
            &cache.take_map(),
            "2026-12-01T00:00:00Z",
        )
        .unwrap();

        let first_updated = JellyfinItem {
            id: "m-tag-1".into(),
            name: "First".into(),
            item_type: "Movie".into(),
            tags: Some(vec!["other-tag".into()]),
            ..Default::default()
        };
        let second_updated = JellyfinItem {
            id: "m-tag-2".into(),
            name: "Second".into(),
            item_type: "Movie".into(),
            tags: Some(vec!["shared-tag".into()]),
            ..Default::default()
        };
        let errors = update_mapped_items(
            &db_path,
            &map_path,
            &client,
            &[first_updated, second_updated],
            0,
        )
        .unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        let check = Connection::open(&db_path).unwrap();
        let linked: i64 = check
            .query_row(
                "SELECT COUNT(*) FROM tag t JOIN tag_link l ON l.tag_id=t.tag_id
                 WHERE t.name='shared-tag' AND l.media_type='movie' AND l.media_id=?1",
                params![second_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(linked, 1, "recreated tag must be joined to the second movie");
    }

    #[test]
    fn library_identity_round_trips_and_old_rebuild_keeps_it() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("jellykodi_map.db");
        let ident = LibraryIdentity {
            server_id: "srv-1".into(),
            user_id: "u1".into(),
            server_url: "http://old.test:8096".into(),
        };
        MapDb::set_library_identity(&path, &ident).unwrap();
        assert_eq!(MapDb::library_identity(&path).unwrap(), Some(ident.clone()));

        MapDb::rebuild_and_finalize(&path, 0, &[], &[], true, "2026-01-01T00:00:00Z").unwrap();
        assert_eq!(MapDb::library_identity(&path).unwrap(), Some(ident));

        let updated = LibraryIdentity {
            server_id: "srv-2".into(),
            user_id: "u2".into(),
            server_url: "https://new.test".into(),
        };
        MapDb::rebuild_and_finalize_with_identity(
            &path,
            0,
            &[],
            &[],
            true,
            "2026-01-02T00:00:00Z",
            &updated,
        )
        .unwrap();
        assert_eq!(MapDb::library_identity(&path).unwrap(), Some(updated));
    }

    #[test]
    fn rewrite_art_urls_replaces_only_matching_origin() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("MyVideos150.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE art (media_id INTEGER, media_type TEXT, type TEXT, url TEXT);
             INSERT INTO art VALUES (1,'movie','poster','http://old.test:8096/Items/a/Images/Primary?tag=1');
             INSERT INTO art VALUES (2,'movie','fanart','http://old.test:8096?x=1');
             INSERT INTO art VALUES (3,'movie','poster','http://old.test:8096.evil/x');
             INSERT INTO art VALUES (4,'movie','poster','https://unrelated.test/x');",
        )
        .unwrap();
        drop(conn);

        let updated = rewrite_art_urls_in_place(
            &db_path,
            "http://old.test:8096/",
            "http://new.test:8096",
        )
        .unwrap();
        assert_eq!(updated, 2);

        let conn = Connection::open(&db_path).unwrap();
        let urls: Vec<String> = conn
            .prepare("SELECT url FROM art ORDER BY media_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();
        assert_eq!(
            urls,
            vec![
                "http://new.test:8096/Items/a/Images/Primary?tag=1",
                "http://new.test:8096?x=1",
                "http://old.test:8096.evil/x",
                "https://unrelated.test/x",
            ]
        );
    }

    #[test]
    fn nested_art_base_rewrite_is_idempotent_on_retry() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("MyVideos150.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE art (media_id INTEGER, media_type TEXT, type TEXT, url TEXT);
             INSERT INTO art VALUES (1,'movie','poster','http://host.test:8096/Items/a/Images/Primary');
             INSERT INTO art VALUES (2,'movie','fanart','http://host.test:8096/jellyfin/Items/b/Images/Backdrop');",
        )
        .unwrap();
        drop(conn);

        let first = rewrite_art_urls_in_place(
            &db_path,
            "http://host.test:8096",
            "http://host.test:8096/jellyfin",
        )
        .unwrap();
        assert_eq!(first, 1, "already-nested URL must not be rewritten");
        let second = rewrite_art_urls_in_place(
            &db_path,
            "http://host.test:8096",
            "http://host.test:8096/jellyfin",
        )
        .unwrap();
        assert_eq!(second, 0);

        let conn = Connection::open(&db_path).unwrap();
        let urls: Vec<String> = conn
            .prepare("SELECT url FROM art ORDER BY media_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();
        assert_eq!(
            urls,
            vec![
                "http://host.test:8096/jellyfin/Items/a/Images/Primary",
                "http://host.test:8096/jellyfin/Items/b/Images/Backdrop",
            ]
        );
    }

    #[test]
    fn file_replacement_defers_while_live_database_has_open_handles() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let staging = temp.path().join("staging.db");
        let wal = temp.path().join("MyVideos150.db-wal");
        let conn = Connection::open(&target).unwrap();
        conn.execute(
            "CREATE TABLE movie (idMovie INTEGER, c00 TEXT)",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO movie VALUES (1, 'Original')", [])
            .unwrap();
        std::fs::write(&wal, b"live-wal").unwrap();
        let stg = Connection::open(&staging).unwrap();
        stg.execute(
            "CREATE TABLE movie (idMovie INTEGER, c00 TEXT)",
            [],
        )
        .unwrap();
        stg.execute("INSERT INTO movie VALUES (1, 'Replacement')", [])
            .unwrap();
        drop(stg);

        assert!(database_has_open_handles(&target));
        assert!(database_replacement_deferred_reason(&target).is_some());
        let err = replace_live_file(&staging, &target).unwrap_err();
        assert!(err.to_string().contains("busy with open connections"), "{err}");
        assert_eq!(std::fs::read(&wal).unwrap(), b"live-wal");
        assert!(staging.exists());
        let title: String = Connection::open(&target)
            .unwrap()
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Original");

        drop(conn);
        assert!(!database_has_open_handles(&target));
        assert!(database_replacement_deferred_reason(&target).is_none());
        replace_live_file(&staging, &target).unwrap();
        assert!(!staging.exists());
        let title: String = Connection::open(&target)
            .unwrap()
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Replacement");
    }

    #[test]
    fn nested_root_to_items_art_base_rewrite_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("MyVideos150.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE art (media_id INTEGER, media_type TEXT, type TEXT, url TEXT);
             INSERT INTO art VALUES (1,'movie','poster','http://host.test:8096/Items/a/Images/Primary?tag=1');
             INSERT INTO art VALUES (2,'movie','fanart','http://host.test:8096/Items/Items/b/Images/Backdrop?tag=2');",
        )
        .unwrap();
        drop(conn);

        let first = rewrite_art_urls_in_place(
            &db_path,
            "http://host.test:8096",
            "http://host.test:8096/Items",
        )
        .unwrap();
        assert_eq!(first, 1, "old artwork route must be rewritten to the new base");
        let second = rewrite_art_urls_in_place(
            &db_path,
            "http://host.test:8096",
            "http://host.test:8096/Items",
        )
        .unwrap();
        assert_eq!(second, 0, "retry must not prepend the new base twice");

        let conn = Connection::open(&db_path).unwrap();
        let urls: Vec<String> = conn
            .prepare("SELECT url FROM art ORDER BY media_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();
        assert_eq!(
            urls,
            vec![
                "http://host.test:8096/Items/Items/a/Images/Primary?tag=1",
                "http://host.test:8096/Items/Items/b/Images/Backdrop?tag=2",
            ]
        );
    }

    #[test]
    fn backup_lock_timeout_is_deferred() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target.db");
        let dst = temp.path().join("dst.db");
        let holder = Connection::open(&target).unwrap();
        holder
            .execute_batch("CREATE TABLE t (x); BEGIN EXCLUSIVE;")
            .unwrap();
        let err = backup_sqlite(&target, &dst, std::time::Duration::from_millis(50))
            .unwrap_err();
        assert!(matches!(err, JellyError::Deferred(_)), "{err}");
        holder.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn rollback_keeps_journal_when_removed_video_dir_sync_fails() {
        let temp = tempfile::tempdir().unwrap();
        let video_dir = temp.path().join("video");
        std::fs::create_dir_all(&video_dir).unwrap();
        let target = video_dir.join("MyVideos150.db");
        let map_path = temp.path().join("map.db");
        let journal_path = super::super::publication_journal_path(&map_path);
        let mut journal = super::super::PublicationJournal {
            publication_id: "rollback-remove-sync".into(),
            phase: super::super::PublicationPhase::VideoInstalled,
            target_video: target,
            staging_video: temp.path().join("staging.db"),
            target_map: map_path.clone(),
            staging_map: temp.path().join("map-staging.db"),
            backup: temp.path().join("bak.db"),
            target_existed: false,
            backup_created: false,
        };

        struct FailVideoDirSync;
        impl FailVideoDirSync {
            fn arm(dir: &std::path::Path) -> Self {
                super::super::FAIL_PARENT_DIR_SYNC.with(|slot| {
                    *slot.borrow_mut() = Some(dir.to_path_buf());
                });
                Self
            }
        }
        impl Drop for FailVideoDirSync {
            fn drop(&mut self) {
                super::super::FAIL_PARENT_DIR_SYNC.with(|slot| *slot.borrow_mut() = None);
            }
        }

        let err = {
            let _guard = FailVideoDirSync::arm(&video_dir);
            let state = std::sync::Arc::new(crate::state::AppState::new());
            super::super::await_failed_rollback(
                &journal_path,
                &mut journal,
                "journal update failed",
                crate::error::JellyError::Other("orig".into()),
                &state,
            )
            .unwrap_err()
        };
        assert!(
            matches!(err, crate::error::JellyError::RecoveryPending(_)),
            "{err}"
        );
        assert!(journal_path.exists(), "journal must be kept for recovery");

        let cfg = crate::config::Config {
            map_db_path: map_path,
            ..crate::config::Config::default()
        };
        super::super::recover_unfinished_publication(&cfg).unwrap();
        assert!(!journal_path.exists());
    }

    #[test]
    fn rollback_keeps_journal_when_video_dir_sync_fails() {
        let temp = tempfile::tempdir().unwrap();
        let video_dir = temp.path().join("video");
        std::fs::create_dir_all(&video_dir).unwrap();
        let target = video_dir.join("MyVideos150.db");
        let mut conn = open_fresh_db(&target).unwrap();
        conn.execute(
            "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Original')",
            [],
        )
        .unwrap();
        finalize_staging_db(&mut conn).unwrap();
        drop(conn);
        let backup = video_dir.join("backup.db");
        {
            let backup_conn = Connection::open(&backup).unwrap();
            backup_conn
                .execute_batch(
                    "CREATE TABLE movie (idMovie INTEGER PRIMARY KEY);
                     INSERT INTO movie VALUES (1);",
                )
                .unwrap();
        }

        let map_path = temp.path().join("map.db");
        let journal_path = super::super::publication_journal_path(&map_path);
        let mut journal = super::super::PublicationJournal {
            publication_id: "rollback-sync".into(),
            phase: super::super::PublicationPhase::VideoInstalled,
            target_video: target,
            staging_video: temp.path().join("staging.db"),
            target_map: map_path,
            staging_map: temp.path().join("map-staging.db"),
            backup,
            target_existed: true,
            backup_created: true,
        };

        struct FailVideoDirSync;
        impl FailVideoDirSync {
            fn arm(dir: &std::path::Path) -> Self {
                super::super::FAIL_PARENT_DIR_SYNC.with(|slot| {
                    *slot.borrow_mut() = Some(dir.to_path_buf());
                });
                Self
            }
        }
        impl Drop for FailVideoDirSync {
            fn drop(&mut self) {
                super::super::FAIL_PARENT_DIR_SYNC.with(|slot| *slot.borrow_mut() = None);
            }
        }

        let err = {
            let _guard = FailVideoDirSync::arm(&video_dir);
            FAIL_SQLITE_BACKUP.with(|slot| *slot.borrow_mut() = true);
            let state = std::sync::Arc::new(crate::state::AppState::new());
            let result = super::super::await_failed_rollback(
                &journal_path,
                &mut journal,
                "journal update failed",
                crate::error::JellyError::Other("orig".into()),
                &state,
            );
            FAIL_SQLITE_BACKUP.with(|slot| *slot.borrow_mut() = false);
            result.unwrap_err()
        };
        assert!(
            matches!(err, crate::error::JellyError::RecoveryPending(_)),
            "{err}"
        );
        assert!(
            err.to_string().contains("injected parent dir sync failure"),
            "{err}"
        );
        assert!(journal_path.exists(), "journal must be kept for recovery");
        assert_eq!(journal.phase, super::super::PublicationPhase::Rollback);
    }

    #[test]
    fn restore_from_backup_rejects_corrupt_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let backup = temp.path().join("backup.db");
        {
            let conn = Connection::open(&target).unwrap();
            conn.execute_batch("CREATE TABLE movie (idMovie INTEGER PRIMARY KEY); INSERT INTO movie VALUES (1);")
                .unwrap();
        }
        std::fs::write(&backup, b"not-a-sqlite-db").unwrap();
        assert!(restore_from_backup(&backup, &target).is_err());
        let conn = Connection::open(&target).unwrap();
        let movies: i64 = conn
            .query_row("SELECT COUNT(*) FROM movie", [], |row| row.get(0))
            .unwrap();
        assert_eq!(movies, 1, "corrupt snapshot must not overwrite the live database");
    }

    #[test]
    fn restore_from_backup_rejects_empty_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let backup = temp.path().join("backup.db");
        {
            let conn = Connection::open(&target).unwrap();
            conn.execute_batch(
                "CREATE TABLE movie (idMovie INTEGER PRIMARY KEY);
                 INSERT INTO movie VALUES (1);",
            )
            .unwrap();
        }
        std::fs::write(&backup, b"").unwrap();
        assert!(restore_from_backup(&backup, &target).is_err());
        let conn = Connection::open(&target).unwrap();
        let movies: i64 = conn
            .query_row("SELECT COUNT(*) FROM movie", [], |row| row.get(0))
            .unwrap();
        assert_eq!(movies, 1);
    }

    #[test]
    fn restore_from_backup_rejects_damaged_pages() {
        use std::io::{Seek, SeekFrom, Write};
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let backup = temp.path().join("backup.db");
        {
            let conn = Connection::open(&target).unwrap();
            conn.execute_batch(
                "CREATE TABLE movie (idMovie INTEGER PRIMARY KEY);
                 INSERT INTO movie VALUES (1);",
            )
            .unwrap();
        }
        {
            let conn = Connection::open(&backup).unwrap();
            conn.execute_batch(
                "PRAGMA page_size=4096;
                 CREATE TABLE t (x TEXT);",
            )
            .unwrap();
            conn.execute("INSERT INTO t VALUES (?1)", ["a".repeat(20000)])
                .unwrap();
        }
        {
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&backup)
                .unwrap();
            file.seek(SeekFrom::Start(4096)).unwrap();
            file.write_all(&vec![0xAAu8; 4096]).unwrap();
            file.flush().unwrap();
        }
        assert!(restore_from_backup(&backup, &target).is_err());
        let conn = Connection::open(&target).unwrap();
        let movies: i64 = conn
            .query_row("SELECT COUNT(*) FROM movie", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            movies, 1,
            "damaged snapshot must not overwrite the live database"
        );
    }

    #[test]
    fn try_map_read_guard_returns_none_while_swap_lock_is_held() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("jellykodi_map.db");
        let swap = acquire_map_swap_lock(&map_path).unwrap();
        assert!(
            try_acquire_map_read_guard(&map_path).unwrap().is_none(),
            "optional search must not block on a held publication lock"
        );
        drop(swap);
        assert!(try_acquire_map_read_guard(&map_path).unwrap().is_some());
    }

    #[test]
    fn publish_staged_file_defers_when_map_wal_checkpoint_is_busy() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("jellykodi_map.db");
        let staging = temp.path().join("map-staging.db");
        let writer = Connection::open(&map_path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);
                 INSERT INTO meta VALUES ('k', 'v');",
            )
            .unwrap();
        let reader = Connection::open(&map_path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT * FROM meta;")
            .unwrap();
        std::fs::write(&staging, b"new-map").unwrap();

        let err = publish_staged_file(&staging, &map_path).unwrap_err();
        assert!(matches!(err, JellyError::Deferred(_)), "{err}");
        assert!(staging.exists());
        let wal_path = temp.path().join("jellykodi_map.db-wal");
        assert!(wal_path.exists(), "sidecars must not be removed on deferral");

        reader.execute_batch("COMMIT;").unwrap();
        drop(reader);
        drop(writer);
        publish_staged_file(&staging, &map_path).unwrap();
        assert_eq!(std::fs::read(&map_path).unwrap(), b"new-map");
    }

    #[test]
    fn publish_staged_file_waits_for_map_readers_and_removes_stale_wal() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("jellykodi_map.db");
        let staging = temp.path().join("map-staging.db");
        let wal_path = temp.path().join("jellykodi_map.db-wal");
        let writer = Connection::open(&map_path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);
                 INSERT INTO meta VALUES ('k', 'v');",
            )
            .unwrap();
        assert!(wal_path.exists());
        std::fs::write(&staging, b"new-map").unwrap();

        let reader = acquire_map_read_guard(&map_path).unwrap();
        let map_for_thread = map_path.clone();
        let staging_for_thread = staging.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let result = publish_staged_file(&staging_for_thread, &map_for_thread);
            let _ = tx.send(result.is_ok());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(150))
                .is_err(),
            "publication must wait for map readers"
        );
        drop(reader);
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
        );
        handle.join().unwrap();
        drop(writer);
        assert_eq!(std::fs::read(&map_path).unwrap(), b"new-map");
        assert!(!wal_path.exists());
    }

    #[test]
    fn write_busy_probe_detects_and_clears_write_lock() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let conn = Connection::open(&target).unwrap();
        conn.execute_batch("CREATE TABLE movie (idMovie INTEGER, c00 TEXT);")
            .unwrap();
        assert!(database_write_busy_reason(&target).is_none());
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(database_write_busy_reason(&target).is_some());
        conn.execute_batch("ROLLBACK").unwrap();
        assert!(database_write_busy_reason(&target).is_none());
    }

    #[test]
    fn nested_items_to_root_art_base_rewrite_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("MyVideos150.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE art (media_id INTEGER, media_type TEXT, type TEXT, url TEXT);
             INSERT INTO art VALUES (1,'movie','poster','http://host.test:8096/Items/Items/a/Images/Primary?tag=1');
             INSERT INTO art VALUES (2,'movie','fanart','http://host.test:8096/Items/b/Images/Backdrop?tag=2');",
        )
        .unwrap();
        drop(conn);

        let first = rewrite_art_urls_in_place(
            &db_path,
            "http://host.test:8096/Items",
            "http://host.test:8096",
        )
        .unwrap();
        assert_eq!(first, 1, "old artwork route must be rewritten to the new base");
        let second = rewrite_art_urls_in_place(
            &db_path,
            "http://host.test:8096/Items",
            "http://host.test:8096",
        )
        .unwrap();
        assert_eq!(second, 0, "retry must not strip the /Items prefix again");

        let conn = Connection::open(&db_path).unwrap();
        let urls: Vec<String> = conn
            .prepare("SELECT url FROM art ORDER BY media_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();
        assert_eq!(
            urls,
            vec![
                "http://host.test:8096/Items/a/Images/Primary?tag=1",
                "http://host.test:8096/Items/b/Images/Backdrop?tag=2",
            ]
        );
    }

    #[test]
    fn strict_meta_lookup_distinguishes_absent_from_read_errors() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing.db");
        assert_eq!(MapDb::get_meta_strict(&missing, "publication_id").unwrap(), None);

        let empty = temp.path().join("empty.db");
        rusqlite::Connection::open(&empty).unwrap();
        assert_eq!(MapDb::get_meta_strict(&empty, "publication_id").unwrap(), None);

        let map_path = temp.path().join("map.db");
        MapDb::set_meta(&map_path, "publication_id", "pub-1").unwrap();
        assert_eq!(
            MapDb::get_meta_strict(&map_path, "publication_id").unwrap().as_deref(),
            Some("pub-1")
        );
        assert_eq!(MapDb::get_meta_strict(&map_path, "other").unwrap(), None);

        let dir = temp.path().join("directory-db");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(MapDb::get_meta_strict(&dir, "publication_id").is_err());
    }

    #[test]
    fn snapshot_provenance_reports_absent_target_and_keeps_stale_backup() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let staging = temp.path().join("staging.db");
        let backup = swap_backup_path(&target, false);
        std::fs::write(&backup, b"stale-backup").unwrap();

        let stg = Connection::open(&staging).unwrap();
        stg.execute("CREATE TABLE movie (idMovie INTEGER, c00 TEXT)", [])
            .unwrap();
        stg.execute("INSERT INTO movie VALUES (1, 'Fresh')", [])
            .unwrap();
        drop(stg);

        let outcome =
            swap_into_place_with_snapshot(&staging, &target, &backup, false).unwrap();
        assert!(outcome.live_updated);
        assert!(!outcome.target_existed);
        assert!(!outcome.backup_created);
        assert_eq!(std::fs::read(&backup).unwrap(), b"stale-backup");
        assert!(target.exists());

        let title: String = Connection::open(&target)
            .unwrap()
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Fresh");
    }
}
