//! GraphQL data projection and common filter semantics.
use super::AppState;
#[path = "graph_sql.rs"]
mod sql;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

#[derive(Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct AdminStatsScope {
    pub stats: bool,
    pub tasks: bool,
    pub workers: bool,
    pub libraries: bool,
}

#[derive(Clone, Copy, Default)]
struct TitleStats {
    total: usize,
    owned: usize,
    complete: usize,
    up_to_date: usize,
}

#[derive(Clone, Default)]
pub struct TitleCatalog {
    base: Arc<Vec<Value>>,
    base_index: Arc<HashMap<String, usize>>,
    base_names: Arc<Vec<Option<Box<str>>>>,
    base_names_lower: Arc<crate::titledb::FlatLowerStrings>,
    base_publishers: Arc<Vec<Option<Box<str>>>>,
    base_title_ids: Arc<Vec<Box<str>>>,
    overlaid_bits: Vec<u64>,
    overlays: HashMap<usize, Value>,
    extras: Vec<Value>,
    extra_index: HashMap<String, usize>,
}

impl TitleCatalog {
    fn from_cache(cache: crate::titledb::TitleRecordCache) -> Self {
        let words = cache.records.len().div_ceil(64);
        Self {
            base: cache.records,
            base_index: cache.index,
            base_names: cache.names,
            base_names_lower: cache.names_lower,
            base_publishers: cache.publishers,
            base_title_ids: cache.title_ids,
            overlaid_bits: vec![0u64; words],
            overlays: HashMap::new(),
            extras: Vec::new(),
            extra_index: HashMap::new(),
        }
    }

    pub fn from_vec(extras: Vec<Value>) -> Self {
        let mut extra_index = HashMap::with_capacity(extras.len());
        for (idx, title) in extras.iter().enumerate() {
            if let Some(id) = title.get("titleId").and_then(Value::as_str) {
                extra_index.insert(id.to_ascii_uppercase(), idx);
            }
        }
        Self {
            base: Arc::new(Vec::new()),
            base_index: Arc::new(HashMap::new()),
            base_names: Arc::new(Vec::new()),
            base_names_lower: Arc::new(crate::titledb::FlatLowerStrings::default()),
            base_publishers: Arc::new(Vec::new()),
            base_title_ids: Arc::new(Vec::new()),
            overlaid_bits: Vec::new(),
            overlays: HashMap::new(),
            extras,
            extra_index,
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.base.len() + self.extras.len()
    }

    fn is_overlaid(&self, idx: usize) -> bool {
        (self.overlaid_bits[idx >> 6] & (1u64 << (idx & 63))) != 0
    }

    pub fn contains_id(&self, id: &str) -> bool {
        self.base_index.contains_key(id) || self.extra_index.contains_key(id)
    }

    pub fn get(&self, id: &str) -> Option<&Value> {
        if let Some(&idx) = self.base_index.get(id) {
            if self.is_overlaid(idx) {
                return self.overlays.get(&idx);
            }
            return self.base.get(idx);
        }
        self.extra_index.get(id).and_then(|&idx| self.extras.get(idx))
    }

    pub fn take(&mut self, id: &str) -> Option<Value> {
        if let Some(&idx) = self.base_index.get(id) {
            if self.is_overlaid(idx) {
                return self.overlays.remove(&idx);
            }
            return self.base.get(idx).cloned();
        }
        let &idx = self.extra_index.get(id)?;
        let val = std::mem::take(&mut self.extras[idx]);
        (!val.is_null()).then_some(val)
    }

    fn get_mut_or_overlay(&mut self, id: &str) -> Option<&mut Value> {
        if let Some(&idx) = self.base_index.get(id) {
            self.overlaid_bits[idx >> 6] |= 1u64 << (idx & 63);
            let base = &self.base;
            return Some(self.overlays.entry(idx).or_insert_with(|| base[idx].clone()));
        }
        self.extra_index.get(id).copied().and_then(|idx| self.extras.get_mut(idx))
    }

    fn push_extra(&mut self, id: String, value: Value) {
        let idx = self.extras.len();
        self.extras.push(value);
        self.extra_index.insert(id, idx);
    }

    pub fn iter(&self) -> impl Iterator<Item = &Value> {
        let has_overlays = !self.overlays.is_empty();
        let base_iter = self.base.iter().enumerate().map(move |(idx, val)| {
            if has_overlays && self.is_overlaid(idx) {
                self.overlays.get(&idx).unwrap_or(val)
            } else {
                val
            }
        });
        base_iter.chain(self.extras.iter())
    }

    fn iter_mut_overlaid(&mut self) -> impl Iterator<Item = &mut Value> {
        self.overlays.values_mut().chain(self.extras.iter_mut())
    }
}

#[derive(Clone, Default)]
pub struct GraphData {
    pub titles: TitleCatalog,
    pub apps: Vec<Value>,
    pub files: Vec<Value>,
    pub libraries: Vec<Value>,
    pub tasks: Vec<Value>,
    pub workers: Vec<Value>,
    pub can_admin: bool,
    pub local_media_enabled: bool,
    pub media: Option<crate::media::MediaCatalog>,
    ownership: HashMap<String, Value>,
    title_stats: Option<TitleStats>,
    precomputed_stats: Option<Value>,
}
impl GraphData {
    pub fn empty(can_admin: bool) -> Self {
        Self { can_admin, local_media_enabled: true, ..Self::default() }
    }
    #[cfg(test)]
    pub async fn load(state: &AppState, can_admin: bool) -> anyhow::Result<Self> {
        Self::load_scoped(state, can_admin, false, None, true, true).await
    }
    pub async fn load_with_media(
        state: &AppState,
        can_admin: bool,
        hydrate_media: bool,
    ) -> anyhow::Result<Self> {
        Self::load_scoped(state, can_admin, false, None, true, hydrate_media).await
    }
    /// Lightweight loader for queries that only access `stats`, `tasks`, `task`,
    /// `workers`, or `libraries` (avoids parsing ~30k `TitleDB` JSON rows and media slots).
    pub async fn load_admin_or_stats(
        state: &AppState,
        can_admin: bool,
        scope: AdminStatsScope,
    ) -> anyhow::Result<Self> {
        let Some(storage) = &state.storage else {
            return Self::load_scoped(state, can_admin, false, None, true, false).await;
        };
        let mut data = Self { can_admin, ..Self::default() };
        if scope.tasks {
            data.tasks = crate::tasks::list(storage).await?;
        }
        if scope.workers {
            data.workers = crate::tasks::workers(state).await?;
        }
        if scope.stats {
            data.populate_stats(state, storage, scope.libraries).await?;
        } else if scope.libraries {
            for library in storage.list_libraries().await? {
                data.libraries.push(json!({
                    "id": library.id.to_string(),
                    "path": library.path,
                    "unavailableSince": library.unavailable_since,
                    "lastScan": library.last_scan.map(|n| n.to_string())
                }));
            }
        }
        Ok(data)
    }

    #[allow(clippy::too_many_lines)]
    async fn populate_stats(
        &mut self,
        state: &AppState,
        storage: &crate::storage::Storage,
        populate_libraries: bool,
    ) -> anyhow::Result<()> {
        let can_admin = self.can_admin;
        let (libs, app_counts, stored_files, title_counts, override_ids) = storage
            .with_connection(move |conn| {
                let mut stmt =
                    conn.prepare_cached("SELECT id, path, last_scan, unavailable_since FROM libraries ORDER BY id")?;
                let libs = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<i64>>(2)?,
                            r.get::<_,Option<String>>(3)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let mut stmt = conn.prepare_cached(
                    "SELECT upper(app_type), owned, COUNT(*) FROM apps GROUP BY upper(app_type), owned",
                )?;
                let app_counts = stmt
                    .query_map([], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? == 1, r.get::<_, usize>(2)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let stored_files = if can_admin {
                    let mut stmt = conn.prepare_cached(
                        "SELECT id, signature_valid, hash_valid, hash_modified FROM files",
                    )?;
                    let rows = stmt
                        .query_map([], |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, Option<i64>>(1)?.map(|v| v == 1),
                                r.get::<_, Option<i64>>(2)?.map(|v| v == 1),
                                r.get::<_, Option<i64>>(3)?.map(|v| v == 1),
                            ))
                        })?
                        .collect::<Result<Vec<_>, _>>()?;
                    rows
                } else {
                    Vec::new()
                };

                let title_counts: (usize, usize, usize) = conn
                    .prepare_cached(
                        "SELECT COALESCE(SUM(CASE WHEN have_base=1 THEN 1 ELSE 0 END),0), \
                         COALESCE(SUM(CASE WHEN have_base=1 AND complete=1 THEN 1 ELSE 0 END),0), \
                         COALESCE(SUM(CASE WHEN have_base=1 AND up_to_date=1 THEN 1 ELSE 0 END),0) \
                         FROM titles",
                    )?
                    .query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;

                let mut stmt = conn.prepare_cached(
                    "SELECT title_id FROM extracted_title_overrides UNION SELECT title_id FROM title_overrides",
                )?;
                let override_ids = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;

                Ok((libs, app_counts, stored_files, title_counts, override_ids))
            })
            .await?;

        let mut libraries_map = BTreeMap::<String, (u64, u64)>::new();
        for (id, path, last_scan, unavailable_since) in libs {
            if can_admin {
                libraries_map.insert(path.clone(), (0, 0));
            }
            if populate_libraries {
                self.libraries.push(json!({
                    "id": id.to_string(),
                    "path": path,
                    "unavailableSince": unavailable_since,
                    "lastScan": last_scan.map(|n| n.to_string()),
                }));
            }
        }

        let (total_files, total_size, identified_files, unidentified_files, extensions, verdicts) =
            if can_admin {
                let verdicts_by_id: HashMap<_, _> =
                    stored_files.into_iter().map(|(id, s, h, m)| (id, (s, h, m))).collect();
                let catalog_files = state.catalog.read().await.files_arc();
                let mut extensions = BTreeMap::<String, (u64, u64)>::new();
                let mut verdicts = BTreeMap::<String, (u64, u64)>::new();
                let mut total_size = 0u64;
                let mut identified = 0usize;
                for file in catalog_files.as_ref() {
                    total_size += file.size;
                    if file.title_id.is_some() {
                        identified += 1;
                    }
                    let ext =
                        file.relative_path.extension().and_then(|s| s.to_str()).unwrap_or_default();
                    let ext_bucket = extensions.entry(ext.to_owned()).or_default();
                    ext_bucket.0 += 1;
                    ext_bucket.1 += file.size;

                    let root = file.library_root.to_string_lossy();
                    let lib_bucket = libraries_map.entry(root.into_owned()).or_default();
                    lib_bucket.0 += 1;
                    lib_bucket.1 += file.size;

                    let id = i64::try_from(file.id).unwrap_or(i64::MAX);
                    let status = verdicts_by_id.get(&id).map_or("UNVERIFIED", |&(sig, hash, m)| {
                        crate::content::verification::status(sig, hash, m)
                    });
                    let v_bucket = verdicts.entry(status.to_owned()).or_default();
                    v_bucket.0 += 1;
                    v_bucket.1 += file.size;
                }
                let total_files = catalog_files.len();
                (
                    total_files,
                    total_size,
                    identified,
                    total_files - identified,
                    extensions,
                    verdicts,
                )
            } else {
                (0, 0, 0, 0, BTreeMap::new(), BTreeMap::new())
            };

        let mut total_apps = 0usize;
        let mut owned_apps = 0usize;
        let mut by_type = [0usize; 3];
        let mut owned_by_type = [0usize; 3];
        for (app_type, owned, count) in app_counts {
            total_apps += count;
            if owned {
                owned_apps += count;
            }
            let idx = match app_type.as_str() {
                "BASE" => Some(0),
                "DLC" => Some(1),
                "UPDATE" => Some(2),
                _ => None,
            };
            if let Some(i) = idx {
                by_type[i] += count;
                if owned {
                    owned_by_type[i] += count;
                }
            }
        }
        let types = ["BASE", "DLC", "UPDATE"]
            .into_iter()
            .enumerate()
            .filter(|&(i, _)| by_type[i] > 0)
            .map(|(i, key)| json!({"key": key, "count": by_type[i], "owned": owned_by_type[i]}))
            .collect::<Vec<_>>();
        let buckets = |map: BTreeMap<String, (u64, u64)>| {
            map.into_iter()
                .map(|(key, (count, size))| json!({"key": key, "count": count, "size": size}))
                .collect::<Vec<_>>()
        };
        let verdicts_arr = [
            "VALID",
            "REPACK",
            "MODIFIED",
            "CORRUPT",
            "SIGNATURE_OK",
            "SIGNATURE_FAILED",
            "UNVERIFIED",
        ]
        .map(|status| {
            let (count, size) = verdicts.get(status).copied().unwrap_or_default();
            json!({"status": status, "count": count, "size": size})
        });

        let total = state.titledb.catalogue_count_with_overrides(&override_ids).await;
        let (owned, complete, up_to_date) = title_counts;
        self.title_stats = Some(TitleStats { total, owned, complete, up_to_date });
        self.precomputed_stats = Some(json!({
            "totalFiles": total_files,
            "totalSize": total_size,
            "identifiedFiles": identified_files,
            "unidentifiedFiles": unidentified_files,
            "totalTitles": total,
            "ownedTitles": owned,
            "completeTitles": complete,
            "upToDateTitles": up_to_date,
            "totalApps": total_apps,
            "ownedApps": owned_apps,
            "appsByType": types,
            "filesByExtension": can_admin.then(|| buckets(extensions)),
            "filesByLibrary": can_admin.then(|| buckets(libraries_map)),
            "filesByVerificationStatus": can_admin.then_some(verdicts_arr),
        }));
        Ok(())
    }

    /// Fast loader for `titles`-only GraphQL queries backed by SQLite: skips
    /// `apps`, `files`, `libraries`, `tasks`, `workers`, and `versions`, and
    /// stores ownership and media side-tables without cloning `TitleDB` `BTreeMap`s.
    pub async fn load_titles_catalog(
        state: &AppState,
        can_admin: bool,
        hydrate_media: bool,
    ) -> anyhow::Result<Self> {
        let Some(storage) = &state.storage else {
            return Self::load_with_media(state, can_admin, hydrate_media).await;
        };
        let mut data = Self { can_admin, local_media_enabled: true, ..Self::default() };
        data.titles = TitleCatalog::from_cache(state.titledb.cached_records().await);
        let (overrides, stored_titles, media) = storage
            .with_connection(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT title_id, record, 'extract' FROM extracted_title_overrides \
                     UNION ALL SELECT title_id, record, 'custom' FROM title_overrides",
                )?;
                let overrides = stmt
                    .query_map([], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let mut stmt = conn.prepare_cached(
                    "SELECT title_id, have_base, up_to_date, complete FROM titles",
                )?;
                let stored_titles = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)? == 1,
                            r.get::<_, i64>(2)? == 1,
                            r.get::<_, i64>(3)? == 1,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let media = if hydrate_media {
                    Some(crate::media::load_slots_and_assets_conn(conn, None)?)
                } else {
                    None
                };
                Ok((overrides, stored_titles, media))
            })
            .await?;

        for (raw_id, raw_record, source) in overrides {
            let id = raw_id.to_ascii_uppercase();
            if let Ok(Value::Object(record)) = serde_json::from_str::<Value>(&raw_record) {
                if let Some(title) = data.titles.get_mut_or_overlay(&id) {
                    for (key, value) in record {
                        if !value.is_null() && (source != "extract" || title[&key].is_null()) {
                            title[key] = value;
                        }
                    }
                    if source != "extract" {
                        title["source"] = Value::String(source);
                    }
                } else {
                    let mut title = Value::Object(record);
                    title["titleId"] = id.clone().into();
                    title["_catalogue"] = Value::Bool(true);
                    if source != "extract" {
                        title["source"] = Value::String(source);
                    }
                    data.titles.push_extra(id, title);
                }
            }
        }
        data.ownership.reserve(stored_titles.len());
        for (raw_id, have_base, up_to_date, complete) in stored_titles {
            let upper = raw_id.to_ascii_uppercase();
            let valid_hex =
                raw_id.len() == 16 && raw_id.bytes().all(|byte| byte.is_ascii_hexdigit());
            if valid_hex && !data.titles.contains_id(&upper) {
                data.titles.push_extra(
                    upper.clone(),
                    json!({"titleId": raw_id, "source": "unrecognized", "_catalogue": false}),
                );
            }
            data.ownership.insert(
                upper,
                json!({"haveBase": have_base, "upToDate": up_to_date, "complete": complete}),
            );
        }
        normalize_overlaid_titles(&mut data.titles);
        data.local_media_enabled = state.settings.read().await.local_media.enabled;
        data.media = media;
        Ok(data)
    }
    pub async fn load_apps(state: &AppState, can_admin: bool) -> anyhow::Result<Self> {
        // The storage-free fallback discovers synthetic apps while hydrating
        // TitleDB, so it still needs the complete metadata snapshot.
        Self::load_scoped(state, can_admin, state.storage.is_some(), None, true, true).await
    }
    pub async fn load_titles(
        state: &AppState,
        can_admin: bool,
        ids: Vec<String>,
    ) -> anyhow::Result<Self> {
        Self::load_scoped(state, can_admin, true, Some(ids), true, true).await
    }
    #[allow(clippy::too_many_lines)]
    #[allow(clippy::fn_params_excessive_bools)] // Independent authorization and selected-field hydration gates.
    async fn load_scoped(
        state: &AppState,
        can_admin: bool,
        apps_only: bool,
        scope: Option<Vec<String>>,
        hydrate_files: bool,
        hydrate_media: bool,
    ) -> anyhow::Result<Self> {
        let mut data = Self { can_admin, local_media_enabled: true, ..Self::default() };
        if !apps_only {
            data.titles = TitleCatalog::from_cache(state.titledb.cached_records().await);
        }
        let mut title_overrides = Vec::new();
        let mut links = BTreeMap::<String, Vec<String>>::new();
        let mut stored_titles = Vec::new();
        let mut media_catalog = None;
        if let Some(storage) = &state.storage {
            let scope_json = serde_json::to_string(&scope)?;
            let has_scope = scope.is_some();
            // Run all SQLite reads (including libraries, scoped file IDs, and media) in one hop.
            let (file_ids, apps, stored_files, links_found, overrides, titles, libs, media) =
                storage
                    .with_connection(move |conn| {
                        fn query(
                            conn: &rusqlite::Connection,
                            sql: &str,
                            scope: &str,
                        ) -> Result<Vec<Value>, crate::storage::StorageError> {
                            let sql = if scope == "null" {
                                sql.to_string()
                            } else {
                                let condition = if sql.contains("UNION ALL") {
                                    "title_id IN (SELECT value FROM json_each(?1) UNION SELECT a.app_id FROM apps a JOIN titles t ON a.title_id=t.id WHERE t.title_id IN (SELECT value FROM json_each(?1)))"
                                } else if sql.contains("FROM apps a") {
                                    "t.title_id IN (SELECT value FROM json_each(?1))"
                                } else if sql.contains("FROM available_app_files") {
                                    "app_id IN (SELECT a.id FROM apps a JOIN titles t ON a.title_id=t.id WHERE t.title_id IN (SELECT value FROM json_each(?1)))"
                                } else if sql.contains("FROM files") {
                                    "id IN (SELECT af.file_id FROM app_files af JOIN apps a ON af.app_id=a.id JOIN titles t ON a.title_id=t.id WHERE t.title_id IN (SELECT value FROM json_each(?1)))"
                                } else {
                                    "title_id IN (SELECT value FROM json_each(?1))"
                                };
                                if sql.contains("UNION ALL") {
                                    sql.replace(" UNION ALL ", &format!(" WHERE {condition} UNION ALL "))
                                        + &format!(" WHERE {condition}")
                                } else {
                                    format!("{sql} WHERE {condition}")
                                }
                            };
                            let mut stmt = conn.prepare_cached(&sql)?;
                            let names = stmt
                                .column_names()
                                .iter()
                                .map(|s| (*s).to_string())
                                .collect::<Vec<_>>();
                            let rows = stmt.query_map(
                                rusqlite::params_from_iter((scope != "null").then_some(scope)),
                                |r| {
                                    let mut value = serde_json::Map::new();
                                    for (i, name) in names.iter().enumerate() {
                                        let item = match r.get_ref(i)? {
                                            rusqlite::types::ValueRef::Integer(n) => json!(n),
                                            rusqlite::types::ValueRef::Real(n) => json!(n),
                                            rusqlite::types::ValueRef::Text(s) => {
                                                json!(String::from_utf8_lossy(s))
                                            }
                                            rusqlite::types::ValueRef::Null
                                            | rusqlite::types::ValueRef::Blob(_) => Value::Null,
                                        };
                                        value.insert(name.clone(), item);
                                    }
                                    Ok(Value::Object(value))
                                },
                            )?;
                            Ok(rows.collect::<Result<Vec<_>, _>>()?)
                        }
                        let file_ids = if hydrate_files && has_scope {
                            let mut stmt = conn.prepare(
                                "SELECT DISTINCT af.file_id FROM app_files af JOIN apps a ON af.app_id=a.id JOIN titles t ON a.title_id=t.id WHERE t.title_id IN (SELECT value FROM json_each(?1))",
                            )?;
                            let rows = stmt
                                .query_map([&scope_json], |r| r.get::<_, i64>(0))?
                                .collect::<Result<BTreeSet<_>, _>>()?;
                            Some(rows)
                        } else {
                            None
                        };
                        let apps = query(
                            conn,
                            "SELECT a.id,t.title_id AS titleId,a.app_id AS appId,CAST(a.app_version AS INTEGER) AS appVersion,a.app_type AS appType,a.display_version AS displayVersion,a.owned FROM apps a JOIN titles t ON a.title_id=t.id",
                            &scope_json,
                        )?;
                        let stored_files = if hydrate_files {
                            query(
                                conn,
                                "SELECT id,download_token AS downloadToken,library_id AS libraryId,download_count AS downloadCount,identification_type AS identificationType,identification_error AS identificationError,identification_attempts AS identificationAttempts,nb_content AS nbContent,organized,signature_valid AS signatureValid,hash_valid AS hashValid,hash_modified AS hashModified,verification_error AS verificationError,verified_at AS verifiedAt,mtime,added_at AS addedAt FROM files",
                                &scope_json,
                            )?
                        } else {
                            Vec::new()
                        };
                        let links_found = if hydrate_files {
                            query(conn, "SELECT app_id,file_id FROM available_app_files", &scope_json)?
                        } else {
                            Vec::new()
                        };
                        let overrides = query(
                            conn,
                            "SELECT title_id,record,'extract' AS source FROM extracted_title_overrides UNION ALL SELECT title_id,record,'custom' AS source FROM title_overrides",
                            &scope_json,
                        )?;
                        let titles = query(
                            conn,
                            "SELECT title_id AS titleId,have_base AS haveBase,up_to_date AS upToDate,complete FROM titles",
                            &scope_json,
                        )?;
                        let libs = if hydrate_files {
                            let mut lib_stmt = conn
                                .prepare("SELECT id, path, last_scan, unavailable_since FROM libraries ORDER BY id")?;
                            let rows = lib_stmt
                                .query_map([], |r| {
                                    Ok((
                                        r.get::<_, i64>(0)?,
                                        r.get::<_, String>(1)?,
                                        r.get::<_, Option<i64>>(2)?,
                            r.get::<_,Option<String>>(3)?,
                                    ))
                                })?
                                .collect::<Result<Vec<_>, _>>()?;
                            rows
                        } else {
                            Vec::new()
                        };
                        let media = if hydrate_media {
                            Some(crate::media::load_slots_and_assets_conn(
                                conn,
                                has_scope.then_some(scope_json.as_str()),
                            )?)
                        } else {
                            None
                        };
                        Ok((
                            file_ids,
                            apps,
                            stored_files,
                            links_found,
                            overrides,
                            titles,
                            libs,
                            media,
                        ))
                    })
                    .await?;
            media_catalog = media;
            let files = if hydrate_files {
                let catalog_files = state.catalog.read().await.files_arc();
                catalog_files
                    .iter()
                    .filter(|file| {
                        file_ids
                            .as_ref()
                            .is_none_or(|ids| ids.contains(&i64::try_from(file.id).unwrap_or(-1)))
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            data.apps = apps;
            stored_titles = titles;
            for app in &mut data.apps {
                app["id"] = app["id"].to_string().into();
                app["owned"] = json!(app["owned"].as_i64() == Some(1));
                app["appType"] =
                    app["appType"].as_str().unwrap_or("BASE").to_ascii_uppercase().into();
            }
            for link in links_found {
                links
                    .entry(link["app_id"].to_string())
                    .or_default()
                    .push(link["file_id"].to_string());
            }
            for (id, path, last_scan, unavailable_since) in libs {
                data.libraries.push(json!({"id":id.to_string(),"path":path,"unavailableSince":unavailable_since,"lastScan":last_scan.map(|n|n.to_string())}));
            }
            let stored_by_id: std::collections::HashMap<i64, Value> = stored_files
                .into_iter()
                .filter_map(|stored| stored["id"].as_i64().map(|id| (id, stored)))
                .collect();
            for file in &files {
                let mut value = file_value(file, &data.libraries);
                if let Some(stored) = stored_by_id.get(&i64::try_from(file.id).unwrap_or(i64::MAX))
                {
                    for (key, item) in stored.as_object().into_iter().flatten() {
                        if key == "id" {
                            continue;
                        }
                        let item = if matches!(
                            key.as_str(),
                            "organized" | "signatureValid" | "hashValid" | "hashModified"
                        ) && !item.is_null()
                        {
                            json!(item.as_i64() == Some(1))
                        } else {
                            item.clone()
                        };
                        value[key] = item;
                    }
                }
                value["verificationStatus"] = crate::content::verification::status(
                    value["signatureValid"].as_bool(),
                    value["hashValid"].as_bool(),
                    value["hashModified"].as_bool(),
                )
                .into();
                data.files.push(value);
            }
            title_overrides = overrides;
            if scope.is_none() && !apps_only {
                data.tasks = crate::tasks::list(storage).await?;
                data.workers = crate::tasks::workers(state).await?;
            }
        } else {
            let files = if hydrate_files {
                state.catalog.read().await.files_arc()
            } else {
                Arc::new(Vec::new())
            };
            for file in files.as_ref() {
                data.files.push(file_value(file, &[]));
                let identities = if file.identified_contents.is_empty() {
                    file.title_id
                        .as_ref()
                        .map(|id| {
                            vec![crate::catalog::IdentifiedContent {
                                title_id: crate::storage::base_title_id(id, file.kind),
                                app_id: id.clone(),
                                version: file.version.unwrap_or(0),
                                kind: file.kind,
                            }]
                        })
                        .unwrap_or_default()
                } else {
                    file.identified_contents.clone()
                };
                for identity in identities {
                    let id = format!("{}:{}", identity.app_id, identity.version);
                    links.entry(id.clone()).or_default().push(file.id.to_string());
                    if data.apps.iter().any(|app| app["id"] == id) {
                        continue;
                    }
                    data.apps.push(json!({"id":id,"titleId":identity.title_id,"appId":identity.app_id,"appVersion":identity.version,"appType":match identity.kind {crate::catalog::ContentKind::Update=>"UPDATE",crate::catalog::ContentKind::Dlc=>"DLC",_=>"BASE"},"owned":true}));
                }
            }
        }
        if apps_only {
            let mut ids = data
                .apps
                .iter()
                .flat_map(|app| ["titleId", "appId"].map(|key| app[key].as_str()))
                .flatten()
                .map(str::to_string)
                .collect::<BTreeSet<_>>();
            ids.extend(scope.iter().flatten().cloned());
            let mut scoped_titles = state.titledb.records_for_ids(&ids).await;
            for title in &mut scoped_titles {
                if let Value::Object(map) = title {
                    map.insert("_catalogue".to_owned(), Value::Bool(true));
                }
            }
            data.titles = TitleCatalog::from_vec(scoped_titles);
        }
        for row in title_overrides {
            let id = row["title_id"].as_str().unwrap_or_default().to_ascii_uppercase();
            if let Ok(Value::Object(record)) =
                serde_json::from_str::<Value>(row["record"].as_str().unwrap_or("{}"))
            {
                if let Some(title) = data.titles.get_mut_or_overlay(&id) {
                    for (key, value) in record {
                        if !value.is_null() && (row["source"] != "extract" || title[&key].is_null())
                        {
                            title[key] = value;
                        }
                    }
                    if row["source"] != "extract" {
                        title["source"] = row["source"].clone();
                    }
                } else {
                    let mut title = Value::Object(record);
                    title["titleId"] = id.clone().into();
                    title["_catalogue"] = Value::Bool(true);
                    if row["source"] != "extract" {
                        title["source"] = row["source"].clone();
                    }
                    data.titles.push_extra(id, title);
                }
            }
        }
        data.local_media_enabled = state.settings.read().await.local_media.enabled;
        let tracked = if state.storage.is_some() { &stored_titles } else { &data.apps }
            .iter()
            .filter_map(|a| a["titleId"].as_str().map(str::to_string))
            .collect::<BTreeSet<_>>();
        let valid_tracked: BTreeSet<String> = tracked
            .iter()
            .filter(|id| id.len() == 16 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .cloned()
            .collect();
        let versions_map = state.titledb.versions_for_ids(&valid_tracked).await;
        for id in &valid_tracked {
            if state.storage.is_none() {
                add_known(&mut data.apps, id, id, 0, "BASE");
            }
            let upper = id.to_ascii_uppercase();
            if !data.titles.contains_id(&upper) {
                data.titles.push_extra(
                    upper,
                    json!({"titleId":id,"source":"unrecognized","_catalogue":false}),
                );
            }
            let update = format!("{}800", &id[..13]);
            if let Some(versions) = versions_map.get(id) {
                if state.storage.is_none() {
                    for &version in &versions.versions {
                        add_known(&mut data.apps, id, &update, version, "UPDATE");
                    }
                }
                if !versions.release_dates.is_empty() {
                    for app in data.apps.iter_mut().filter(|a| a["appId"] == update) {
                        if let Some(date) =
                            app["appVersion"].as_u64().and_then(|v| versions.release_dates.get(&v))
                        {
                            app["releaseDate"] = date.clone().into();
                        }
                    }
                }
            }
            if state.storage.is_none() {
                for dlc in state.titledb.dlc_for_title(id).await {
                    add_known(&mut data.apps, id, &dlc.title_id, dlc.version.unwrap_or(0), "DLC");
                }
            }
        }
        if hydrate_files || state.storage.is_none() {
            for app in &mut data.apps {
                app["_fileIds"] = json!(
                    links.get(app["id"].as_str().unwrap_or_default()).cloned().unwrap_or_default()
                );
            }
        }
        let prefer_multicontent = (hydrate_files || state.storage.is_none())
            && state.settings.read().await.library.management.deduplication.prefer_multicontent;
        hydrate_downloads(&mut data, prefer_multicontent);
        let mut apps_by_title: HashMap<&str, Vec<&Value>> = HashMap::new();
        for app in &data.apps {
            if let Some(title_id) = app["titleId"].as_str() {
                apps_by_title.entry(title_id).or_default().push(app);
            }
        }
        let stored_by_title: HashMap<&str, &Value> =
            stored_titles.iter().filter_map(|t| t["titleId"].as_str().map(|id| (id, t))).collect();
        // Base TitleDB rows already have normalized fields and `ownership: null`;
        // only overlay tracked/owned titles and normalize overlaid/extra records.
        for id in &tracked {
            let upper = id.to_ascii_uppercase();
            if let Some(title) = data.titles.get_mut_or_overlay(&upper) {
                let ownership = stored_by_title.get(id.as_str()).map_or_else(
                    || {
                        let apps = apps_by_title.get(id.as_str()).map_or(&[][..], Vec::as_slice);
                        let base = apps.iter().any(|a| a["owned"] == true && a["appType"] == "BASE");
                        let latest = apps
                            .iter()
                            .filter(|a| a["appType"] == "UPDATE")
                            .filter_map(|a| a["appVersion"].as_u64())
                            .max();
                        let have = apps
                            .iter()
                            .filter(|a| a["appType"] == "UPDATE" && a["owned"] == true)
                            .filter_map(|a| a["appVersion"].as_u64())
                            .max();
                        let complete = apps
                            .iter()
                            .filter(|a| a["appType"] == "DLC")
                            .all(|a| a["owned"] == true);
                        json!({"haveBase":base,"upToDate":have>=latest,"complete":complete})
                    },
                    |stored| json!({"haveBase":stored["haveBase"] == 1,"upToDate":stored["upToDate"] == 1,"complete":stored["complete"] == 1}),
                );
                if let Some(map) = title.as_object_mut() {
                    map.insert("ownership".to_owned(), ownership);
                }
            }
        }
        normalize_overlaid_titles(&mut data.titles);
        data.media = media_catalog;
        Ok(data)
    }
    fn ownership_for<'a>(&'a self, row: &'a Value) -> Option<&'a Value> {
        row.get("ownership").filter(|v| !v.is_null()).or_else(|| {
            if self.ownership.is_empty() {
                None
            } else {
                row.get("titleId")
                    .and_then(Value::as_str)
                    .and_then(|id| self.ownership.get(&id.to_ascii_uppercase()))
            }
        })
    }
    pub fn title(&self, id: &Value) -> Value {
        let id = id.as_str().unwrap_or_default().to_ascii_uppercase();
        let mut val = self.titles.get(&id).cloned().unwrap_or(Value::Null);
        if let Some(own) = self.ownership.get(&id) {
            if let Some(map) = val.as_object_mut() {
                map.insert("ownership".to_owned(), own.clone());
            }
        }
        val
    }
    pub fn take_title(&mut self, id: &Value) -> Value {
        let id = id.as_str().unwrap_or_default().to_ascii_uppercase();
        let mut val = self.titles.take(&id).unwrap_or(Value::Null);
        if let Some(own) = self.ownership.get(&id) {
            if let Some(map) = val.as_object_mut() {
                map.insert("ownership".to_owned(), own.clone());
            }
        }
        val
    }
    pub fn stats(&self) -> Value {
        if let Some(stats) = &self.precomputed_stats {
            return stats.clone();
        }
        let mut extensions = BTreeMap::<String, (u64, u64)>::new();
        let mut libraries = BTreeMap::<String, (u64, u64)>::new();
        let mut verdicts = BTreeMap::<String, (u64, u64)>::new();
        for lib in &self.libraries {
            libraries.insert(lib["path"].as_str().unwrap_or_default().into(), (0, 0));
        }
        for file in &self.files {
            let size = file["size"].as_u64().unwrap_or(0);
            for (map, key) in [
                (&mut extensions, file["extension"].as_str().unwrap_or_default()),
                (&mut libraries, file["_root"].as_str().unwrap_or_default()),
                (&mut verdicts, file["verificationStatus"].as_str().unwrap_or("UNVERIFIED")),
            ] {
                let bucket = map.entry(key.into()).or_default();
                bucket.0 += 1;
                bucket.1 += size;
            }
        }
        let buckets = |map: BTreeMap<String, (u64, u64)>| {
            map.into_iter()
                .map(|(key, (count, size))| json!({"key":key,"count":count,"size":size}))
                .collect::<Vec<_>>()
        };
        let types=["BASE","DLC","UPDATE"].into_iter().filter(|key| self.apps.iter().any(|app| app["appType"] == *key)).map(|key|json!({"key":key,"count":self.apps.iter().filter(|a|a["appType"]==key).count(),"owned":self.apps.iter().filter(|a|a["appType"]==key && a["owned"]==true).count()})).collect::<Vec<_>>();
        let verdicts = [
            "VALID",
            "REPACK",
            "MODIFIED",
            "CORRUPT",
            "SIGNATURE_OK",
            "SIGNATURE_FAILED",
            "UNVERIFIED",
        ]
        .map(|status| {
            let (count, size) = verdicts.get(status).copied().unwrap_or_default();
            json!({"status":status,"count":count,"size":size})
        });
        let title_stats = self.title_stats.unwrap_or_else(|| {
            let owned = self
                .titles
                .iter()
                .filter(|t| t["ownership"]["haveBase"] == true)
                .collect::<Vec<_>>();
            TitleStats {
                total: self.titles.iter().filter(|t| t["_catalogue"] != false).count(),
                owned: owned.len(),
                complete: owned.iter().filter(|t| t["ownership"]["complete"] == true).count(),
                up_to_date: owned.iter().filter(|t| t["ownership"]["upToDate"] == true).count(),
            }
        });
        json!({"totalFiles":if self.can_admin {self.files.len()}else{0},"totalSize":if self.can_admin {self.files.iter().filter_map(|f|f["size"].as_u64()).sum::<u64>()}else{0},"identifiedFiles":if self.can_admin {self.files.iter().filter(|f|f["identified"]==true).count()}else{0},"unidentifiedFiles":if self.can_admin {self.files.iter().filter(|f|f["identified"]!=true).count()}else{0},"totalTitles":title_stats.total,"ownedTitles":title_stats.owned,"completeTitles":title_stats.complete,"upToDateTitles":title_stats.up_to_date,"totalApps":self.apps.len(),"ownedApps":self.apps.iter().filter(|a|a["owned"]==true).count(),"appsByType":types,"filesByExtension":self.can_admin.then(||buckets(extensions)),"filesByLibrary":self.can_admin.then(||buckets(libraries)),"filesByVerificationStatus":self.can_admin.then_some(verdicts)})
    }
}
fn normalize_overlaid_titles(titles: &mut TitleCatalog) {
    for title in titles.iter_mut_overlaid() {
        let Some(map) = title.as_object_mut() else {
            continue;
        };
        map.entry("ownership".to_owned()).or_insert(Value::Null);
        for key in [
            "releaseDate",
            "isDemo",
            "nsuId",
            "numberOfPlayers",
            "parentId",
            "rank",
            "rating",
            "size",
            "version",
        ] {
            if let Some(val) = map.get_mut(key) {
                if !val.is_null() && !val.is_string() {
                    *val = Value::String(val.to_string());
                }
            }
        }
        for key in ["category", "ratingContent", "regions", "languages", "screenshots", "ids"] {
            if let Some(val) = map.get_mut(key) {
                if let Some(raw) = val.as_str() {
                    *val = serde_json::from_str::<Value>(raw)
                        .ok()
                        .filter(Value::is_array)
                        .unwrap_or(Value::Null);
                }
            }
        }
    }
}

fn add_known(apps: &mut Vec<Value>, title: &str, id: &str, version: u64, kind: &str) {
    if !apps.iter().any(|a| a["appId"] == id && a["appVersion"] == version) {
        apps.push(json!({"id":format!("{id}:{version}"),"titleId":title,"appId":id,"appVersion":version,"appType":kind,"owned":false}));
    }
}
fn file_value(file: &crate::catalog::ContentFile, libraries: &[Value]) -> Value {
    let library =
        libraries.iter().find(|l| l["path"] == file.library_root.to_string_lossy().as_ref());
    json!({"id":file.id.to_string(),"libraryId":library.and_then(|l|l["id"].as_str()?.parse::<i64>().ok()).unwrap_or(0),"filename":file.name,"folder":file.relative_path.parent().map(|p|p.to_string_lossy()),"extension":file.relative_path.extension().and_then(|s|s.to_str()).unwrap_or_default(),"size":file.size,"compressed":matches!(file.relative_path.extension().and_then(|s|s.to_str()),Some("nsz"|"xcz")),"multicontent":file.is_multicontent(),"nbContent":file.identified_contents.len().max(usize::from(file.title_id.is_some())),"identified":file.title_id.is_some(),"identificationAttempts":0,"organized":false,"downloadCount":0,"verificationStatus":"UNVERIFIED","filepath":file.library_root.join(&file.relative_path),"_root":file.library_root})
}

fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    // UTF-8 continuation/leading bytes are >= 0x80, so an ASCII needle can never
    // false-match inside a multi-byte character; memchr2 uses NEON/AVX2 SIMD.
    if needle_lower.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        if n.len() > h.len() {
            return false;
        }
        let first_lo = n[0];
        let first_hi = first_lo.to_ascii_uppercase();
        let tail = &n[1..];
        let limit = h.len() - n.len();
        let mut pos = 0;
        while pos <= limit {
            let Some(rel) = memchr::memchr2(first_lo, first_hi, &h[pos..=limit]) else {
                return false;
            };
            let idx = pos + rel;
            if h[idx + 1..idx + n.len()].iter().zip(tail).all(|(a, b)| a.to_ascii_lowercase() == *b)
            {
                return true;
            }
            pos = idx + 1;
        }
        return false;
    }
    haystack.to_lowercase().contains(needle_lower)
}

enum CompiledOp<'a> {
    Eq(&'a Value),
    Contains(String),
    In(&'a [Value]),
    NotIn(&'a [Value]),
    Gte(f64),
    Lte(f64),
    Has(&'a Value),
    HasAny(&'a [Value]),
    HasAll(&'a [Value]),
    AlwaysFalse,
}

struct CompiledField<'a> {
    key: &'a str,
    ownership: bool,
    ops: Vec<CompiledOp<'a>>,
}

fn compile_filter(filter: &Value) -> Vec<CompiledField<'_>> {
    let Some(fields) = filter.as_object() else {
        return Vec::new();
    };
    let mut compiled = Vec::with_capacity(fields.len());
    for (key, wanted) in fields {
        if wanted.is_null() {
            continue;
        }
        let ownership = matches!(key.as_str(), "haveBase" | "upToDate" | "complete");
        let ops = wanted.as_object().map_or_else(
            || vec![CompiledOp::Eq(wanted)],
            |operators| {
                operators
                    .iter()
                    .filter(|(_, v)| !v.is_null())
                    .map(|(op, val)| match op.as_str() {
                        "eq" => CompiledOp::Eq(val),
                        "contains" => val.as_str().map_or(CompiledOp::AlwaysFalse, |s| {
                            CompiledOp::Contains(s.to_lowercase())
                        }),
                        "in" => {
                            val.as_array().map_or(CompiledOp::AlwaysFalse, |a| CompiledOp::In(a))
                        }
                        "notIn" => {
                            val.as_array().map_or(CompiledOp::AlwaysFalse, |a| CompiledOp::NotIn(a))
                        }
                        "gte" => val.as_f64().map_or(CompiledOp::AlwaysFalse, CompiledOp::Gte),
                        "lte" => val.as_f64().map_or(CompiledOp::AlwaysFalse, CompiledOp::Lte),
                        "has" => CompiledOp::Has(val),
                        "hasAny" => val
                            .as_array()
                            .map_or(CompiledOp::AlwaysFalse, |a| CompiledOp::HasAny(a)),
                        "hasAll" => val
                            .as_array()
                            .map_or(CompiledOp::AlwaysFalse, |a| CompiledOp::HasAll(a)),
                        _ => CompiledOp::AlwaysFalse,
                    })
                    .collect()
            },
        );
        compiled.push(CompiledField { key: key.as_str(), ownership, ops });
    }
    compiled
}

fn matches_compiled(
    value: &Value,
    fields: &[CompiledField<'_>],
    ownership_override: Option<&Value>,
) -> bool {
    const FALSE: Value = Value::Bool(false);
    const NULL: Value = Value::Null;
    fields.iter().all(|field| {
        let actual: &Value = if field.ownership {
            ownership_override
                .or_else(|| value.get("ownership"))
                .and_then(|o| o.get(field.key))
                .unwrap_or(&FALSE)
        } else {
            value.get(field.key).unwrap_or(&NULL)
        };
        field.ops.iter().all(|op| match op {
            CompiledOp::Eq(wanted) => actual == *wanted,
            CompiledOp::Contains(needle) => {
                actual.as_str().is_some_and(|a| contains_ignore_case(a, needle))
            }
            CompiledOp::In(list) => list.is_empty() || list.contains(actual),
            CompiledOp::NotIn(list) => !list.contains(actual),
            CompiledOp::Gte(bound) => actual.as_f64().is_some_and(|a| a >= *bound),
            CompiledOp::Lte(bound) => actual.as_f64().is_some_and(|a| a <= *bound),
            CompiledOp::Has(wanted) => actual.as_array().is_some_and(|list| list.contains(wanted)),
            CompiledOp::HasAny(wanted) => {
                wanted.is_empty()
                    || actual.as_array().is_some_and(|list| wanted.iter().any(|v| list.contains(v)))
            }
            CompiledOp::HasAll(wanted) => {
                actual.as_array().is_some_and(|list| wanted.iter().all(|v| list.contains(v)))
            }
            CompiledOp::AlwaysFalse => false,
        })
    })
}

fn sqlite_integer(value: &str) -> i64 {
    let value = value.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let negative = value.starts_with('-');
    value.strip_prefix(['-', '+']).unwrap_or(value).bytes().take_while(u8::is_ascii_digit).fold(
        0_i64,
        |n, digit| {
            let digit = i64::from(digit - b'0');
            if negative {
                n.saturating_mul(10).saturating_sub(digit)
            } else {
                n.saturating_mul(10).saturating_add(digit)
            }
        },
    )
}

enum SortKey {
    Null,
    U64(u64),
    I64(i64),
    F64(f64),
    Str(String),
}

enum TieKey<'a> {
    U64(u64),
    Borrowed(&'a str),
    Owned(String),
}

fn sort_key_from_value(v: &Value) -> SortKey {
    if v.is_null() {
        SortKey::Null
    } else if let Some(n) = v.as_u64() {
        SortKey::U64(n)
    } else if let Some(n) = v.as_i64() {
        SortKey::I64(n)
    } else if let Some(f) = v.as_f64() {
        SortKey::F64(f)
    } else {
        SortKey::Str(v.as_str().unwrap_or_default().to_lowercase())
    }
}

#[allow(clippy::cast_precision_loss)] // Matches serde_json's float comparison when mixed with f64.
fn cmp_sort_key(a: &SortKey, b: &SortKey) -> std::cmp::Ordering {
    match (a, b) {
        (SortKey::U64(a), SortKey::U64(b)) => a.cmp(b),
        (SortKey::I64(a), SortKey::I64(b)) => a.cmp(b),
        (SortKey::U64(a), SortKey::I64(b)) => i128::from(*a).cmp(&i128::from(*b)),
        (SortKey::I64(a), SortKey::U64(b)) => i128::from(*a).cmp(&i128::from(*b)),
        (SortKey::F64(a), SortKey::F64(b)) => a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal),
        (SortKey::U64(a), SortKey::F64(b)) => {
            (*a as f64).partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
        }
        (SortKey::F64(a), SortKey::U64(b)) => {
            a.partial_cmp(&(*b as f64)).unwrap_or(std::cmp::Ordering::Equal)
        }
        (SortKey::I64(a), SortKey::F64(b)) => {
            (*a as f64).partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
        }
        (SortKey::F64(a), SortKey::I64(b)) => {
            a.partial_cmp(&(*b as f64)).unwrap_or(std::cmp::Ordering::Equal)
        }
        (SortKey::Str(a), SortKey::Str(b)) => a.cmp(b),
        _ => std::cmp::Ordering::Equal,
    }
}

fn match_str_ops(actual: Option<&str>, ops: &[CompiledOp<'_>]) -> Option<bool> {
    let mut matched = true;
    for op in ops {
        match op {
            CompiledOp::Contains(needle) => {
                if !actual.is_some_and(|a| contains_ignore_case(a, needle)) {
                    matched = false;
                    break;
                }
            }
            CompiledOp::Eq(wanted) => {
                let w = wanted.as_str()?;
                if actual != Some(w) {
                    matched = false;
                    break;
                }
            }
            _ => return None,
        }
    }
    Some(matched)
}

fn base_title_matches(
    catalog: &TitleCatalog,
    ownership: &HashMap<String, Value>,
    idx: usize,
    fields: &[CompiledField<'_>],
) -> bool {
    let mut deferred_start = None;
    for (i, field) in fields.iter().enumerate() {
        if field.ownership {
            const FALSE: Value = Value::Bool(false);
            let actual = if ownership.is_empty() {
                &FALSE
            } else {
                ownership
                    .get(catalog.base_title_ids[idx].as_ref())
                    .and_then(|o| o.get(field.key))
                    .unwrap_or(&FALSE)
            };
            let ok = field.ops.iter().all(|op| match op {
                CompiledOp::Eq(wanted) => actual == *wanted,
                CompiledOp::In(list) => list.is_empty() || list.contains(actual),
                CompiledOp::NotIn(list) => !list.contains(actual),
                _ => false,
            });
            if !ok {
                return false;
            }
            continue;
        }
        let col_match = match field.key {
            "name" => match_str_ops(catalog.base_names[idx].as_deref(), &field.ops),
            "publisher" => match_str_ops(catalog.base_publishers[idx].as_deref(), &field.ops),
            "titleId" => match_str_ops(Some(&catalog.base_title_ids[idx]), &field.ops),
            _ => None,
        };
        if let Some(ok) = col_match {
            if !ok {
                return false;
            }
        } else {
            deferred_start = Some(i);
            break;
        }
    }
    deferred_start.is_none_or(|start| {
        let own = (!ownership.is_empty())
            .then(|| ownership.get(catalog.base_title_ids[idx].as_ref()))
            .flatten();
        matches_compiled(&catalog.base[idx], &fields[start..], own)
    })
}

#[allow(clippy::too_many_lines)]
pub fn select_titles(data: &GraphData, args: &Value, paginate: bool) -> Value {
    if data.titles.base.is_empty() {
        return select_iter(data.titles.extras.iter(), args, "Title", data, paginate);
    }
    let compiled_filter = compile_filter(&args["filter"]);
    let owned_arg = args.get("owned").and_then(Value::as_bool);
    let filter_owned = args.get("filter").and_then(|f| f.get("owned")).and_then(Value::as_bool);
    let require_owned = owned_arg == Some(true) || filter_owned == Some(true);
    let require_unowned = owned_arg == Some(false) || filter_owned == Some(false);
    let require_catalogue = owned_arg != Some(true);
    let search_lower = args.get("search").and_then(Value::as_str).map(str::to_lowercase);
    let has_app_type = args.get("appType").and_then(Value::as_array).is_some_and(|t| !t.is_empty());
    let has_complex =
        has_app_type || args.get("complete").is_some() || args.get("upToDate").is_some();
    if has_complex {
        return select_iter(data.titles.iter(), args, "Title", data, paginate);
    }

    let mut filtered_refs: Vec<&Value> = Vec::new();
    let catalog = &data.titles;
    let has_side_ownership = !data.ownership.is_empty();
    // Un-overlaid base rows always have `_catalogue: true`.
    if require_owned && !require_unowned {
        if has_side_ownership {
            for title_id in data.ownership.keys() {
                let Some(&idx) = catalog.base_index.get(title_id) else {
                    continue;
                };
                if catalog.is_overlaid(idx) {
                    continue;
                }
                if !compiled_filter.is_empty()
                    && !base_title_matches(catalog, &data.ownership, idx, &compiled_filter)
                {
                    continue;
                }
                if let Some(search) = search_lower.as_deref() {
                    let name_hit = catalog.base_names[idx]
                        .as_deref()
                        .is_some_and(|n| contains_ignore_case(n, search));
                    let id_hit = contains_ignore_case(&catalog.base_title_ids[idx], search);
                    if !name_hit && !id_hit {
                        continue;
                    }
                }
                filtered_refs.push(&catalog.base[idx]);
            }
        }
    } else if !require_owned {
        // Fast path: if a `name: { contains: needle }` filter is present, sweep the
        // contiguous lowercased names buffer once via SIMD `memmem` instead of visiting all 30k rows.
        let name_contains = compiled_filter.iter().find_map(|f| {
            if f.key != "name" {
                return None;
            }
            f.ops.iter().find_map(|op| match op {
                CompiledOp::Contains(n) if !n.is_empty() && !n.contains('\0') => Some(n.as_str()),
                _ => None,
            })
        });
        let single_name_contains = name_contains.is_some()
            && compiled_filter.len() == 1
            && compiled_filter[0].ops.len() == 1;
        // A non-hex `search` string can never match a 16-char hex `titleId`, so we can
        // sweep the flat lowercased names buffer via SIMD `memmem` instead of all 30k rows.
        let search_name_only = name_contains.is_none()
            && search_lower.as_deref().is_some_and(|s| {
                !s.is_empty() && !s.contains('\0') && !s.bytes().all(|b| b.is_ascii_hexdigit())
            });
        let sweep_needle =
            name_contains.or_else(|| search_name_only.then_some(search_lower.as_deref()).flatten());
        let has_overlays = !catalog.overlays.is_empty();
        if let Some(needle) = sweep_needle {
            for idx in catalog.base_names_lower.find_indices(needle) {
                if has_overlays && catalog.is_overlaid(idx) {
                    continue;
                }
                if require_unowned
                    && has_side_ownership
                    && data.ownership.contains_key(catalog.base_title_ids[idx].as_ref())
                {
                    continue;
                }
                if !single_name_contains
                    && !compiled_filter.is_empty()
                    && !base_title_matches(catalog, &data.ownership, idx, &compiled_filter)
                {
                    continue;
                }
                if !search_name_only {
                    if let Some(search) = search_lower.as_deref() {
                        let name_hit = catalog.base_names[idx]
                            .as_deref()
                            .is_some_and(|n| contains_ignore_case(n, search));
                        let id_hit = contains_ignore_case(&catalog.base_title_ids[idx], search);
                        if !name_hit && !id_hit {
                            continue;
                        }
                    }
                }
                filtered_refs.push(&catalog.base[idx]);
            }
        } else {
            let base_len = catalog.base.len();
            for idx in 0..base_len {
                if has_overlays && catalog.is_overlaid(idx) {
                    continue;
                }
                if require_unowned
                    && has_side_ownership
                    && data.ownership.contains_key(catalog.base_title_ids[idx].as_ref())
                {
                    continue;
                }
                if !compiled_filter.is_empty()
                    && !base_title_matches(catalog, &data.ownership, idx, &compiled_filter)
                {
                    continue;
                }
                if let Some(search) = search_lower.as_deref() {
                    let name_hit = catalog.base_names[idx]
                        .as_deref()
                        .is_some_and(|n| contains_ignore_case(n, search));
                    let id_hit = contains_ignore_case(&catalog.base_title_ids[idx], search);
                    if !name_hit && !id_hit {
                        continue;
                    }
                }
                filtered_refs.push(&catalog.base[idx]);
            }
        }
    }
    let check_owned = owned_arg.is_some() || filter_owned.is_some();
    for row in catalog.overlays.values().chain(catalog.extras.iter()) {
        if require_catalogue && row.get("_catalogue") == Some(&Value::Bool(false)) {
            continue;
        }
        let own = data.ownership_for(row);
        if check_owned {
            let owned = own.is_some();
            if [owned_arg, filter_owned].into_iter().flatten().any(|wanted| wanted != owned) {
                continue;
            }
        }
        if !compiled_filter.is_empty() && !matches_compiled(row, &compiled_filter, own) {
            continue;
        }
        if let Some(search) = search_lower.as_deref() {
            if ![
                row.get("name").and_then(Value::as_str),
                row.get("titleId").and_then(Value::as_str),
                row.get("appId").and_then(Value::as_str),
                row.get("filename").and_then(Value::as_str),
            ]
            .into_iter()
            .flatten()
            .any(|text| contains_ignore_case(text, search))
            {
                continue;
            }
        }
        filtered_refs.push(row);
    }
    finish_select(filtered_refs, args, "Title", data, false, paginate)
}

pub fn select(
    rows: impl AsRef<[Value]>,
    args: &Value,
    kind: &str,
    data: &GraphData,
    paginate: bool,
) -> Value {
    select_iter(rows.as_ref().iter(), args, kind, data, paginate)
}

#[allow(clippy::too_many_lines)] // Shared filtering and ordering for the public query contract.
fn select_iter<'a>(
    rows: impl Iterator<Item = &'a Value>,
    args: &Value,
    kind: &str,
    data: &'a GraphData,
    paginate: bool,
) -> Value {
    const NULL: Value = Value::Null;

    let grouped = kind == "App" && args["groupByAppId"] == true;
    let mut row_filter = args["filter"].clone();
    if grouped {
        if let Some(fields) = row_filter.as_object_mut() {
            fields.remove("owned");
        }
    }
    let compiled_filter = compile_filter(&row_filter);
    let is_title = kind == "Title";
    let is_app = kind == "App";
    let owned_arg = args.get("owned").and_then(Value::as_bool);
    let filter_owned = args.get("filter").and_then(|f| f.get("owned")).and_then(Value::as_bool);
    let check_owned = owned_arg.is_some() || filter_owned.is_some();
    let require_catalogue = is_title && owned_arg != Some(true);
    let app_types = args.get("appType").and_then(Value::as_array).filter(|t| !t.is_empty());
    let complete_arg = args.get("complete").and_then(Value::as_bool);
    let up_to_date_arg = args.get("upToDate").and_then(Value::as_bool);
    let search_lower = args.get("search").and_then(Value::as_str).map(str::to_lowercase);
    let need_title_lookup =
        is_app && (complete_arg.is_some() || up_to_date_arg.is_some() || search_lower.is_some());
    let lookup_title = |id: &Value| -> &Value {
        id.as_str().and_then(|s| data.titles.get(&s.to_ascii_uppercase())).unwrap_or(&NULL)
    };

    let filtered_refs: Vec<&Value> = rows
        .filter(|row| {
            if require_catalogue && row.get("_catalogue") == Some(&Value::Bool(false)) {
                return false;
            }
            let row_own = if is_title { data.ownership_for(row) } else { None };
            if check_owned {
                let owned = if is_title {
                    row_own.is_some()
                } else {
                    row.get("owned") == Some(&Value::Bool(true))
                };
                if [owned_arg, filter_owned]
                    .into_iter()
                    .flatten()
                    .any(|wanted| (!grouped || wanted) && wanted != owned)
                {
                    return false;
                }
            }
            if !compiled_filter.is_empty() && !matches_compiled(row, &compiled_filter, row_own) {
                return false;
            }
            if let Some(types) = app_types {
                if !types.contains(&row["appType"]) {
                    return false;
                }
            }
            let title: &Value = if need_title_lookup { lookup_title(&row["titleId"]) } else { row };
            let title_own = data.ownership_for(title);
            if let Some(wanted) = complete_arg {
                let is_complete =
                    title_own.is_some_and(|o| o.get("complete") == Some(&Value::Bool(true)));
                if row["appType"] != "BASE" || is_complete != wanted {
                    return false;
                }
            }
            if let Some(wanted) = up_to_date_arg {
                let have = if row["appType"] == "BASE" {
                    title_own.is_some_and(|o| o.get("upToDate") == Some(&Value::Bool(true)))
                } else {
                    let latest = data
                        .apps
                        .iter()
                        .filter(|a| a["appId"] == row["appId"])
                        .filter_map(|a| a["appVersion"].as_u64())
                        .max();
                    data.apps.iter().any(|a| {
                        a["appId"] == row["appId"]
                            && a["owned"] == true
                            && a["appVersion"].as_u64() == latest
                    })
                };
                if have != wanted {
                    return false;
                }
            }
            if let Some(search) = search_lower.as_deref() {
                let own_title = lookup_title(&row["appId"]);
                if ![
                    own_title.get("name").and_then(Value::as_str),
                    title.get("name").and_then(Value::as_str),
                    row.get("titleId").and_then(Value::as_str),
                    row.get("appId").and_then(Value::as_str),
                    row.get("filename").and_then(Value::as_str),
                ]
                .into_iter()
                .flatten()
                .any(|text| contains_ignore_case(text, search))
                {
                    return false;
                }
            }
            true
        })
        .collect();

    finish_select(filtered_refs, args, kind, data, grouped, paginate)
}

#[allow(clippy::too_many_lines)]
fn finish_select<'a>(
    filtered_refs: Vec<&'a Value>,
    args: &Value,
    kind: &str,
    data: &'a GraphData,
    grouped: bool,
    paginate: bool,
) -> Value {
    use std::borrow::Cow;
    const NULL: Value = Value::Null;
    let lookup_title = |id: &Value| -> &Value {
        id.as_str().and_then(|s| data.titles.get(&s.to_ascii_uppercase())).unwrap_or(&NULL)
    };

    let mut rows: Vec<Cow<'_, Value>> = if grouped {
        let mut groups = BTreeMap::<String, Value>::new();
        for row in filtered_refs {
            let id = row["appId"].as_str().unwrap_or_default().to_string();
            if let Some(current) = groups.get_mut(&id) {
                let owned = current["owned"] == true || row["owned"] == true;
                if row["appVersion"].as_u64() > current["appVersion"].as_u64() {
                    *current = row.clone();
                }
                current["owned"] = json!(owned);
            } else {
                groups.insert(id, row.clone());
            }
        }
        groups
            .into_values()
            .filter(|row| {
                [args["owned"].as_bool(), args["filter"]["owned"].as_bool()]
                    .into_iter()
                    .flatten()
                    .all(|wanted| wanted == (row["owned"] == true))
            })
            .map(Cow::Owned)
            .collect()
    } else {
        filtered_refs.into_iter().map(Cow::Borrowed).collect()
    };

    let default_key = if kind == "Title" {
        "titleId"
    } else if grouped {
        "appId"
    } else {
        "id"
    };
    let key = match (kind, args["orderBy"]["field"].as_str().unwrap_or("ID")) {
        ("Title" | "App", "NAME") => "name",
        ("File", "NAME") => "filename",
        ("Title" | "File", "SIZE") => "size",
        ("Title" | "App", "RELEASE_DATE") => "releaseDate",
        ("File", "RELEASE_DATE") => "mtime",
        ("File", "DOWNLOAD_COUNT") => "downloadCount",
        ("File" | "App", "ADDED_AT") => "addedAt",
        ("App", "VERSION") => "appVersion",
        _ => default_key,
    };
    let desc = args["orderBy"]["direction"] == "DESC";

    let mut keyed: Vec<(SortKey, TieKey<'_>, usize)> = rows
        .iter()
        .enumerate()
        .map(|(idx, row)| {
            let sort_key = if kind == "App" && key == "name" {
                sort_key_from_value(lookup_title(&row["titleId"]).get(key).unwrap_or(&NULL))
            } else if kind == "Title" && key == "size" {
                let v = row.get(key).unwrap_or(&NULL);
                if v.is_null() {
                    SortKey::Null
                } else {
                    let n = v
                        .as_i64()
                        .unwrap_or_else(|| sqlite_integer(v.as_str().unwrap_or_default()));
                    u64::try_from(n).map_or(SortKey::I64(n), SortKey::U64)
                }
            } else if key == "id" {
                let v = row.get(key).unwrap_or(&NULL);
                v.as_str()
                    .and_then(|id| id.parse::<u64>().ok())
                    .map_or_else(|| sort_key_from_value(v), SortKey::U64)
            } else {
                sort_key_from_value(row.get(key).unwrap_or(&NULL))
            };
            let tie_val = row.get(default_key).unwrap_or(&NULL);
            let tie_key = if default_key == "id" {
                tie_val.as_str().and_then(|id| id.parse::<u64>().ok()).map_or_else(
                    || {
                        tie_val
                            .as_str()
                            .map_or_else(|| TieKey::Owned(tie_val.to_string()), TieKey::Borrowed)
                    },
                    TieKey::U64,
                )
            } else {
                tie_val
                    .as_str()
                    .map_or_else(|| TieKey::Owned(tie_val.to_string()), TieKey::Borrowed)
            };
            (sort_key, tie_key, idx)
        })
        .collect();

    let cmp_keyed = |(ak, at, ai): &(SortKey, TieKey<'_>, usize),
                     (bk, bt, bi): &(SortKey, TieKey<'_>, usize)| {
        let a_null = matches!(ak, SortKey::Null);
        let b_null = matches!(bk, SortKey::Null);
        let nulls = a_null.cmp(&b_null);
        if nulls != std::cmp::Ordering::Equal {
            return nulls;
        }
        let mut order = cmp_sort_key(ak, bk);
        if desc {
            order = order.reverse();
        }
        order
            .then_with(|| match (at, bt) {
                (TieKey::U64(a), TieKey::U64(b)) => a.cmp(b),
                (TieKey::Borrowed(a), TieKey::Borrowed(b)) => a.cmp(b),
                (TieKey::Owned(a), TieKey::Owned(b)) => a.cmp(b),
                (TieKey::Borrowed(a), TieKey::Owned(b)) => format!("\"{a}\"").cmp(b),
                (TieKey::Owned(a), TieKey::Borrowed(b)) => a.cmp(&format!("\"{b}\"")),
                (TieKey::U64(a), TieKey::Borrowed(b)) => a.to_string().as_str().cmp(*b),
                (TieKey::Borrowed(a), TieKey::U64(b)) => (*a).cmp(b.to_string().as_str()),
                (TieKey::U64(a), TieKey::Owned(b)) => format!("\"{a}\"").cmp(b),
                (TieKey::Owned(a), TieKey::U64(b)) => a.cmp(&format!("\"{b}\"")),
            })
            .then_with(|| ai.cmp(bi))
    };

    let attach_ownership = |mut val: Value| {
        if kind == "Title" && !data.ownership.is_empty() {
            if let Some(own) = val
                .get("titleId")
                .and_then(Value::as_str)
                .and_then(|id| data.ownership.get(&id.to_ascii_uppercase()))
            {
                if let Some(map) = val.as_object_mut() {
                    map.insert("ownership".to_owned(), own.clone());
                }
            }
        }
        val
    };

    if !paginate {
        keyed.sort_by(cmp_keyed);
        let out: Vec<Value> = keyed
            .into_iter()
            .map(|(_, _, idx)| attach_ownership(rows[idx].clone().into_owned()))
            .collect();
        return json!(out);
    }
    let total = keyed.len();
    let cap = if kind == "Title" { 500 } else { 1000 };
    let size = usize::try_from(
        args["pageSize"].as_i64().unwrap_or(if kind == "Title" { 50 } else { 100 }).clamp(1, cap),
    )
    .unwrap_or(100);
    let page = usize::try_from(args["page"].as_i64().unwrap_or(1).max(1)).unwrap_or(usize::MAX);
    let start = page.saturating_sub(1).saturating_mul(size);
    let items: Vec<Value> = if start >= total {
        Vec::new()
    } else {
        let end = start.saturating_add(size).min(total);
        // Partial selection avoids O(N log N) sorting over all 30k catalogue rows for one page.
        if end < total {
            keyed.select_nth_unstable_by(end, cmp_keyed);
        }
        let prefix = &mut keyed[..end];
        if start > 0 && start < end {
            prefix.select_nth_unstable_by(start, cmp_keyed);
            prefix[start..].sort_by(cmp_keyed);
        } else {
            prefix.sort_by(cmp_keyed);
        }
        prefix[start..]
            .iter()
            .map(|(_, _, idx)| attach_ownership(rows[*idx].clone().into_owned()))
            .collect()
    };
    let _ = &mut rows;
    json!({"total":total,"items":items})
}

/// Project installation links without exposing filesystem paths to shop clients.
fn hydrate_downloads(data: &mut GraphData, prefer_multicontent: bool) {
    if !data.files.is_empty() {
        let files_by_id: std::collections::HashMap<&str, &Value> =
            data.files.iter().filter_map(|file| file["id"].as_str().map(|id| (id, file))).collect();
        for app in &mut data.apps {
            let mut copies = app["_fileIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|id| id.as_str().and_then(|key| files_by_id.get(key).copied()))
                .collect::<Vec<_>>();
            copies.sort_by_key(|file| file_rank(file, prefer_multicontent));
            app["addedAt"] = copies
                .iter()
                .filter_map(|file| file["addedAt"].as_str())
                .max()
                .map_or(Value::Null, |v| json!(v));
            if let Some(file) = copies.first() {
                app["downloadUrl"] = file["downloadToken"].as_str().map_or_else(
                    || json!(format!("/api/get_game/{}", file["id"].as_str().unwrap_or_default())),
                    |token| json!(format!("/api/download/{token}")),
                );
                app["downloadSize"] = file["size"].clone();
                app["downloadExtension"] = file["extension"].clone();
            }
        }
    }
    let mut latest_update_by_title: std::collections::HashMap<String, (u64, Value)> =
        std::collections::HashMap::new();
    let mut latest_by_app: std::collections::HashMap<String, (u64, Value)> =
        std::collections::HashMap::new();
    for other in &data.apps {
        if other["owned"] != true {
            continue;
        }
        let version = other["appVersion"].as_u64().unwrap_or(0);
        let summary = || {
            json!({
                "version": other["appVersion"],
                "owned": true,
                "releaseDate": other["releaseDate"],
                "displayVersion": other["displayVersion"],
            })
        };
        if other["appType"] == "UPDATE" {
            if let Some(title_id) = other["titleId"].as_str() {
                let replace =
                    latest_update_by_title.get(title_id).is_none_or(|(best, _)| version >= *best);
                if replace {
                    latest_update_by_title.insert(title_id.to_owned(), (version, summary()));
                }
            }
        }
        if let Some(app_id) = other["appId"].as_str() {
            let replace = latest_by_app.get(app_id).is_none_or(|(best, _)| version >= *best);
            if replace {
                latest_by_app.insert(app_id.to_owned(), (version, summary()));
            }
        }
    }
    for app in &mut data.apps {
        let latest = if app["appType"] == "BASE" {
            app["titleId"].as_str().and_then(|id| latest_update_by_title.get(id)).map(|(_, v)| v)
        } else {
            app["appId"].as_str().and_then(|id| latest_by_app.get(id)).map(|(_, v)| v)
        };
        app["latestOwnedVersion"] = latest.cloned().unwrap_or(Value::Null);
    }
}
/// Same total order for every download-copy field, matching Ownfoil 2.5.0.
fn file_rank(
    file: &Value,
    prefer_multicontent: bool,
) -> (bool, bool, bool, u8, bool, bool, bool, String, u64) {
    (
        matches!(
            file["verificationStatus"].as_str(),
            Some("CORRUPT" | "SIGNATURE_FAILED" | "MODIFIED")
        ),
        (file["multicontent"] == true) != prefer_multicontent,
        file["identificationType"] != "cnmt",
        verification_rank(file["verificationStatus"].as_str().unwrap_or("UNVERIFIED")),
        file["compressed"] != true,
        file["organized"] != true,
        file["addedAt"].is_null(),
        file["addedAt"].as_str().unwrap_or_default().to_string(),
        file["id"].as_str().and_then(|id| id.parse::<u64>().ok()).unwrap_or(0),
    )
}
fn verification_rank(status: &str) -> u8 {
    match status {
        "VALID" => 0,
        "REPACK" => 1,
        "MODIFIED" => 5,
        "SIGNATURE_OK" => 2,
        "UNVERIFIED" => 3,
        "SIGNATURE_FAILED" => 4,
        _ => 6,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_selection_keeps_url_size_extension_together_and_respects_preference() {
        let single = json!({"id":"1","downloadToken":"single","size":10,"extension":"nsz","multicontent":false,"compressed":true,"identificationType":"cnmt","verificationStatus":"VALID"});
        let bundle = json!({"id":"2","downloadToken":"bundle","size":30,"extension":"nsp","multicontent":true,"identificationType":"cnmt","verificationStatus":"VALID"});
        for (prefer, token, size, extension) in
            [(false, "single", 10, "nsz"), (true, "bundle", 30, "nsp")]
        {
            let mut data = GraphData {
                apps: vec![json!({"id":"1","owned":true,"_fileIds":["1","2"]})],
                files: vec![bundle.clone(), single.clone()],
                ..GraphData::default()
            };
            hydrate_downloads(&mut data, prefer);
            assert_eq!(data.apps[0]["downloadUrl"], format!("/api/download/{token}"));
            assert_eq!(data.apps[0]["downloadSize"], size);
            assert_eq!(data.apps[0]["downloadExtension"], extension);
        }
        let mut broken = bundle;
        broken["verificationStatus"] = json!("CORRUPT");
        assert!(file_rank(&single, true) < file_rank(&broken, true));
    }

    fn app_rows() -> Vec<Value> {
        vec![
            json!({"id":"30","appId":"A","titleId":"T","appVersion":9,"owned":true,"releaseDate":"2020","_fileIds":["1"]}),
            json!({"id":"20","appId":"A","titleId":"T","appVersion":65536,"owned":false,"releaseDate":"2024","_fileIds":["2"]}),
            json!({"id":"2","appId":"B","titleId":"T","appVersion":1,"owned":false,"releaseDate":"2022"}),
        ]
    }

    fn ids(rows: &Value, key: &str) -> Vec<Value> {
        rows.as_array().into_iter().flatten().map(|r| r[key].clone()).collect()
    }

    #[test]
    fn grouped_versions_filter_before_selecting_representative() {
        let data = GraphData::default();
        let rows = select(
            app_rows(),
            &json!({"groupByAppId":true,"filter":{"appVersion":{"eq":9}}}),
            "App",
            &data,
            false,
        );
        assert_eq!(ids(&rows, "id"), vec![json!("30")]);
        assert_eq!(rows[0]["releaseDate"], "2020");
        assert_eq!(rows[0]["_fileIds"], json!(["1"]));
        let page = select(
            app_rows(),
            &json!({"groupByAppId":true,"filter":{"appVersion":{"lte":9}},"pageSize":1,"page":2}),
            "App",
            &data,
            true,
        );
        assert_eq!(page["total"], 2);
        assert_eq!(page["items"][0]["appId"], "B");
    }

    #[test]
    fn grouped_owned_queries_choose_latest_owned_version() {
        let data = GraphData::default();
        for ownership in [json!({"owned":true}), json!({"filter":{"owned":true}})] {
            let mut args = ownership;
            args["groupByAppId"] = json!(true);
            let rows = select(app_rows(), &args, "App", &data, false);
            assert_eq!(ids(&rows, "id"), vec![json!("30")]);
            assert_eq!(rows[0]["owned"], true);
            assert_eq!(rows[0]["releaseDate"], "2020");
            assert_eq!(rows[0]["_fileIds"], json!(["1"]));
        }
        for grouped in [false, true] {
            for (owned, filtered) in [(true, false), (false, true)] {
                assert_eq!(
                    select(
                        app_rows(),
                        &json!({"groupByAppId":grouped,"owned":owned,"filter":{"owned":filtered}}),
                        "App",
                        &data,
                        false
                    ),
                    json!([])
                );
            }
        }
        let rows = select(
            app_rows(),
            &json!({"groupByAppId":true,"owned":false,"filter":{"appId":{"eq":"A"},"appVersion":{"gte":65536}}}),
            "App",
            &data,
            false,
        );
        assert_eq!(ids(&rows, "id"), vec![json!("20")]);
        assert_eq!(rows[0]["owned"], false);
        let rows = select(app_rows(), &json!({"owned":true}), "App", &data, false);
        assert_eq!(ids(&rows, "id"), vec![json!("30")]);
    }

    #[test]
    fn grouped_default_and_fallback_order_use_app_id() {
        let data = GraphData::default();
        for field in ["ID", "SIZE", "DOWNLOAD_COUNT"] {
            let rows = select(
                app_rows(),
                &json!({"groupByAppId":true,"orderBy":{"field":field}}),
                "App",
                &data,
                false,
            );
            assert_eq!(ids(&rows, "appId"), vec![json!("A"), json!("B")]);
            let rows = select(
                app_rows(),
                &json!({"groupByAppId":true,"orderBy":{"field":field,"direction":"DESC"}}),
                "App",
                &data,
                false,
            );
            assert_eq!(ids(&rows, "appId"), vec![json!("B"), json!("A")]);
        }
        let rows = select(app_rows(), &json!({"groupByAppId":true}), "App", &data, false);
        assert_eq!(ids(&rows, "appId"), vec![json!("A"), json!("B")]);
        let rows = select(app_rows(), &json!({"orderBy":{"field":"SIZE"}}), "App", &data, false);
        assert_eq!(ids(&rows, "id"), vec![json!("2"), json!("20"), json!("30")]);
    }

    #[test]
    fn title_size_is_numeric_with_nulls_last_and_stable_ties() -> rusqlite::Result<()> {
        let data = GraphData::default();
        let titles = vec![
            json!({"titleId":"B","size":"9"}),
            json!({"titleId":"D","size":null}),
            json!({"titleId":"C","size":"100"}),
            json!({"titleId":"A","size":"9"}),
        ];
        for (direction, expected) in [("ASC", ["A", "B", "C", "D"]), ("DESC", ["C", "A", "B", "D"])]
        {
            let rows = select(
                titles.clone(),
                &json!({"orderBy":{"field":"SIZE","direction":direction}}),
                "Title",
                &data,
                false,
            );
            assert_eq!(ids(&rows, "titleId"), expected.map(|id| json!(id)));
        }
        for text in [
            "",
            "invalid",
            "9.5",
            "  +100bytes",
            "--9",
            "9223372036854775808",
            "-9223372036854775809",
        ] {
            let conn = rusqlite::Connection::open_in_memory()?;
            let expected: i64 =
                conn.query_row("SELECT CAST(?1 AS INTEGER)", [text], |r| r.get(0))?;
            assert_eq!(sqlite_integer(text), expected);
        }
        Ok(())
    }

    #[test]
    fn per_type_fallbacks_and_null_name_ties_use_query_key() {
        let data = GraphData::default();
        let titles = vec![json!({"titleId":"B"}), json!({"titleId":"A"})];
        for field in ["NAME", "VERSION", "ADDED_AT", "DOWNLOAD_COUNT"] {
            let rows =
                select(titles.clone(), &json!({"orderBy":{"field":field}}), "Title", &data, false);
            assert_eq!(ids(&rows, "titleId"), vec![json!("A"), json!("B")]);
        }
        let files = vec![json!({"id":"10","appVersion":0}), json!({"id":"2","appVersion":9})];
        let rows = select(files, &json!({"orderBy":{"field":"VERSION"}}), "File", &data, false);
        assert_eq!(ids(&rows, "id"), vec![json!("2"), json!("10")]);
        let rows = select(
            app_rows(),
            &json!({"groupByAppId":true,"orderBy":{"field":"NAME","direction":"DESC"}}),
            "App",
            &data,
            false,
        );
        assert_eq!(ids(&rows, "appId"), vec![json!("A"), json!("B")]);
    }

    #[test]
    fn app_release_date_is_its_own_not_parent_metadata() {
        let data = GraphData {
            titles: TitleCatalog::from_vec(vec![json!({"titleId":"T","releaseDate":"1900"})]),
            ..GraphData::default()
        };
        for (grouped, expected) in [
            (false, vec![json!("30"), json!("2"), json!("20")]),
            (true, vec![json!("2"), json!("20")]),
        ] {
            let rows = select(
                app_rows(),
                &json!({"groupByAppId":grouped,"orderBy":{"field":"RELEASE_DATE"}}),
                "App",
                &data,
                false,
            );
            assert_eq!(ids(&rows, "id"), expected);
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn sql_app_pages_preserve_grouping_search_and_scoped_relationships() -> anyhow::Result<()>
    {
        use std::sync::Arc;
        use tokio::sync::RwLock;
        let dir = tempfile::tempdir()?;
        let storage = crate::storage::Storage::open(dir.path().join("sql.db")).await?;
        storage.with_connection(|conn| {
            conn.execute_batch("INSERT INTO titles(id,title_id,have_base,up_to_date,complete) VALUES (1,'0100000000001000',1,0,1),(2,'0100000000002000',1,1,0);
                INSERT INTO apps(id,title_id,app_id,app_version,app_type,owned) VALUES (1,1,'0100000000001000','0','BASE',1),(2,1,'0100000000001800','65536','UPDATE',1),(3,1,'0100000000001800','131072','UPDATE',0),(4,1,'0100000000001001','0','DLC',1),(5,2,'0100000000002000','0','BASE',1);")?;
            conn.execute("INSERT INTO title_overrides(title_id,record) VALUES (?1,?2)",rusqlite::params!["0100000000001001",json!({"name":"Éclair Extra Levels"}).to_string()])?;
            Ok(())
        }).await?;
        let (progress, _) = tokio::sync::broadcast::channel(1);
        let state = AppState {
            catalog: Arc::new(RwLock::new(crate::catalog::Catalog::from_files(Vec::new()))),
            library_root: dir.path().to_path_buf(),
            storage: Some(storage),
            scan_lock: Arc::new(tokio::sync::Mutex::new(())),
            settings: Arc::new(RwLock::new(crate::settings::Settings::default())),
            settings_path: dir.path().join("settings.yaml"),
            keys_path: dir.path().join("keys.txt"),
            auth: Arc::new(crate::auth::AuthSettings::from_users(Vec::new())),
            shop: Arc::new(RwLock::new(crate::shop::ShopConfig::default())),
            insecure_admin_cookie: false,
            sessions: super::super::state::SessionStore::new(24),
            titledb: crate::titledb::TitleDb::new(
                crate::config::TitleDbConfig { enabled: false, ..Default::default() },
                dir.path().to_path_buf(),
            ),
            titles_cache: Arc::new(RwLock::new(None)),
            shop_sections_cache: Arc::new(RwLock::new(Vec::new())),
            data_dir: dir.path().to_path_buf(),
            titledb_progress_tx: progress,
        };
        let data = GraphData::load_apps(&state, true).await?;
        for args in [
            json!({}),
            json!({"groupByAppId":true}),
            json!({"groupByAppId":true,"owned":true}),
            json!({"groupByAppId":true,"owned":false}),
            json!({"groupByAppId":true,"owned":true,"filter":{"owned":false}}),
            json!({"groupByAppId":true,"filter":{"appVersion":{"lte":65536}}}),
            json!({"complete":true}),
            json!({"upToDate":false}),
            json!({"appType":["DLC"],"search":"éCLAIR"}),
            json!({"search":"' OR 1=1 --"}),
            json!({"orderBy":{"field":"VERSION","direction":"DESC"},"pageSize":2,"page":2}),
        ] {
            let sql = GraphData::app_page(&state, true, &args).await?;
            let memory = select(data.apps.clone(), &args, "App", &data, true);
            assert_eq!(sql["total"], memory["total"], "{args}");
            assert_eq!(ids(&sql["items"], "id"), ids(&memory["items"], "id"), "{args}");
        }
        let page =
            GraphData::app_page(&state, true, &json!({"appType":["DLC"],"pageSize":1})).await?;
        assert_eq!(page["items"][0]["_titledb"]["name"], "Éclair Extra Levels");
        assert_eq!(page["items"][0]["_title"]["titleId"], "0100000000001000");
        let update = GraphData::app_page(
            &state,
            false,
            &json!({"groupByAppId":true,"owned":true,"appType":["UPDATE"]}),
        )
        .await?;
        assert_eq!(update["items"][0]["appVersion"], 65536);
        assert_eq!(update["items"][0]["latestOwnedVersion"]["version"], 65536);
        Ok(())
    }

    #[tokio::test]
    async fn load_preserves_tracked_titles_without_owned_apps() -> anyhow::Result<()> {
        use std::sync::Arc;
        use tokio::sync::RwLock;

        let dir = tempfile::tempdir()?;
        let storage = crate::storage::Storage::open(dir.path().join("test.db")).await?;
        storage.with_connection(|conn| {
            conn.execute_batch("INSERT INTO titles (title_id,have_base,up_to_date,complete) VALUES ('01000000000AB000',0,1,1);")?;
            Ok(())
        }).await?;
        let (progress, _) = tokio::sync::broadcast::channel(1);
        let mut state = AppState {
            catalog: Arc::new(RwLock::new(crate::catalog::Catalog::from_files(Vec::new()))),
            library_root: dir.path().to_path_buf(),
            storage: Some(storage),
            scan_lock: Arc::new(tokio::sync::Mutex::new(())),
            settings: Arc::new(RwLock::new(crate::settings::Settings::default())),
            settings_path: dir.path().join("settings.yaml"),
            keys_path: dir.path().join("keys.txt"),
            auth: Arc::new(crate::auth::AuthSettings::from_users(Vec::new())),
            shop: Arc::new(RwLock::new(crate::shop::ShopConfig::default())),
            insecure_admin_cookie: false,
            sessions: super::super::state::SessionStore::new(24),
            titledb: crate::titledb::TitleDb::new(
                crate::config::TitleDbConfig { enabled: false, ..Default::default() },
                dir.path().to_path_buf(),
            ),
            titles_cache: Arc::new(RwLock::new(None)),
            shop_sections_cache: Arc::new(RwLock::new(Vec::new())),
            data_dir: dir.path().to_path_buf(),
            titledb_progress_tx: progress,
        };
        let data = GraphData::load(&state, true).await?;
        let title = data.title(&json!("01000000000ab000"));
        assert_eq!(title["ownership"], json!({"haveBase":false,"upToDate":true,"complete":true}));
        assert_eq!(title["source"], "unrecognized");
        assert!(title["name"].is_null());
        assert_eq!(select_titles(&data, &json!({"owned":true}), true)["total"], 1);
        assert_eq!(select_titles(&data, &json!({}), true)["total"], 0);
        assert_eq!(data.stats()["totalTitles"], 0);
        assert_eq!(data.stats()["ownedTitles"], 0);
        state.storage = None;
        for (kind, app_id) in [
            (crate::catalog::ContentKind::Update, "01000000000AB800"),
            (crate::catalog::ContentKind::Dlc, "01000000000AC001"),
        ] {
            *state.catalog.write().await =
                crate::catalog::Catalog::from_files(vec![crate::catalog::ContentFile {
                    id: 1,
                    library_root: dir.path().to_path_buf(),
                    relative_path: "demo.nsp".into(),
                    name: "demo.nsp".into(),
                    size: 10,
                    title_id: Some(app_id.into()),
                    version: Some(1),
                    kind,
                    identified_contents: Vec::new(),
                }]);
            let data = GraphData::load(&state, true).await?;
            let rows = select_titles(&data, &json!({"owned":true}), false);
            assert_eq!(ids(&rows, "titleId"), vec![json!("01000000000AB000")]);
            assert_eq!(rows[0]["ownership"]["haveBase"], false);
        }
        Ok(())
    }

    #[test]
    fn title_populations_and_stats_distinguish_tracking_from_base_ownership() {
        let data = GraphData {
            titles: TitleCatalog::from_vec(vec![
                json!({"titleId":"A","ownership":null}),
                json!({"titleId":"B","ownership":{"haveBase":false,"complete":true,"upToDate":true}}),
                json!({"titleId":"C","ownership":{"haveBase":true,"complete":true,"upToDate":true}}),
                json!({"titleId":"D","_catalogue":false,"ownership":{"haveBase":false,"complete":false,"upToDate":false}}),
            ]),
            ..GraphData::default()
        };
        for (args, expected) in [
            (json!({}), vec!["A", "B", "C"]),
            (json!({"owned":true}), vec!["B", "C", "D"]),
            (json!({"owned":false}), vec!["A"]),
            (json!({"owned":true,"filter":{"haveBase":false}}), vec!["B", "D"]),
        ] {
            let rows = select_titles(&data, &args, false);
            assert_eq!(
                ids(&rows, "titleId"),
                expected.into_iter().map(|id| json!(id)).collect::<Vec<_>>()
            );
        }
        let stats = data.stats();
        assert_eq!(stats["totalTitles"], 3);
        assert_eq!(stats["appsByType"], json!([]));
        for field in ["ownedTitles", "completeTitles", "upToDateTitles"] {
            assert_eq!(stats[field], 1);
        }
        assert_eq!(data.title(&json!("d"))["titleId"], "D");
    }
}
