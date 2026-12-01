//! GraphQL data projection and common filter semantics.
use super::AppState;
#[path = "graph_sql.rs"]
mod sql;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct AdminStatsScope {
    pub stats: bool,
    pub tasks: bool,
    pub workers: bool,
    pub libraries: bool,
}

#[derive(Clone, Default)]
pub struct GraphData {
    pub titles: Vec<Value>,
    pub apps: Vec<Value>,
    pub files: Vec<Value>,
    pub libraries: Vec<Value>,
    pub tasks: Vec<Value>,
    pub workers: Vec<Value>,
    pub can_admin: bool,
}
impl GraphData {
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
        if scope.libraries || scope.stats {
            for library in storage.list_libraries().await? {
                data.libraries.push(json!({
                    "id": library.id.to_string(),
                    "path": library.path,
                    "lastScan": library.last_scan.map(|n| n.to_string())
                }));
            }
        }
        if scope.stats {
            data.populate_stats(state, storage).await?;
        }
        Ok(data)
    }

    async fn populate_stats(
        &mut self,
        state: &AppState,
        storage: &crate::storage::Storage,
    ) -> anyhow::Result<()> {
        let (apps, stored_files, stored_titles, override_ids) = storage
            .with_connection(|conn| {
                let mut stmt = conn.prepare("SELECT app_type, owned FROM apps")?;
                let apps = stmt
                    .query_map([], |r| {
                        Ok(json!({
                            "appType": r.get::<_, String>(0)?.to_ascii_uppercase(),
                            "owned": r.get::<_, i64>(1)? == 1,
                        }))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let mut stmt = conn.prepare(
                    "SELECT id, signature_valid, hash_valid, hash_modified FROM files",
                )?;
                let stored_files = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, Option<i64>>(1)?.map(|v| v == 1),
                            r.get::<_, Option<i64>>(2)?.map(|v| v == 1),
                            r.get::<_, Option<i64>>(3)?.map(|v| v == 1),
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let mut stmt = conn.prepare(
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

                let mut stmt = conn.prepare(
                    "SELECT title_id FROM extracted_title_overrides UNION SELECT title_id FROM title_overrides",
                )?;
                let override_ids = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;

                Ok((apps, stored_files, stored_titles, override_ids))
            })
            .await?;

        self.apps = apps;
        let verdicts_by_id: std::collections::HashMap<_, _> =
            stored_files.into_iter().map(|(id, s, h, m)| (id, (s, h, m))).collect();
        let catalog_files = state.catalog.read().await.files().to_vec();
        for file in &catalog_files {
            let mut value = file_value(file, &self.libraries);
            let id = i64::try_from(file.id).unwrap_or(i64::MAX);
            if let Some(&(sig, hash, modified)) = verdicts_by_id.get(&id) {
                value["verificationStatus"] =
                    crate::content::verification::status(sig, hash, modified).into();
            }
            self.files.push(value);
        }

        let mut catalogue_ids = state.titledb.catalogue_ids().await;
        for id in override_ids {
            catalogue_ids.insert(id);
        }
        let mut owned_map: std::collections::HashMap<String, (bool, bool, bool)> = stored_titles
            .into_iter()
            .map(|(id, have_base, up_to_date, complete)| (id, (have_base, up_to_date, complete)))
            .collect();
        for id in &catalogue_ids {
            let ownership = owned_map.remove(id).map_or(
                Value::Null,
                |(hb, utd, c)| json!({"haveBase": hb, "upToDate": utd, "complete": c}),
            );
            self.titles.push(json!({"titleId": id, "_catalogue": true, "ownership": ownership}));
        }
        for (id, (hb, utd, c)) in owned_map {
            self.titles.push(json!({
                "titleId": id,
                "_catalogue": false,
                "ownership": {"haveBase": hb, "upToDate": utd, "complete": c}
            }));
        }
        Ok(())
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
        let mut data = Self { can_admin, ..Self::default() };
        if !apps_only {
            data.titles = state.titledb.records().await;
        }
        let mut title_overrides = Vec::new();
        let file_ids = if let (Some(storage), Some(ids)) = (&state.storage, &scope) {
            let ids = serde_json::to_string(ids)?;
            Some(storage.with_connection(move |conn| {
                let mut stmt = conn.prepare("SELECT DISTINCT af.file_id FROM app_files af JOIN apps a ON af.app_id=a.id JOIN titles t ON a.title_id=t.id WHERE t.title_id IN (SELECT value FROM json_each(?1))")?;
                let rows = stmt.query_map([ids], |r| r.get::<_,i64>(0))?.collect::<Result<BTreeSet<_>,_>>()?;
                Ok(rows)
            }).await?)
        } else {
            None
        };
        let files = if hydrate_files {
            state
                .catalog
                .read()
                .await
                .files()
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
        let mut links = BTreeMap::<String, Vec<String>>::new();
        let mut stored_titles = Vec::new();
        if let Some(storage) = &state.storage {
            let scope_json = serde_json::to_string(&scope)?;
            let (apps,stored_files,links_found,overrides,titles)=storage.with_connection(move |conn| {
                fn query(conn:&rusqlite::Connection,sql:&str,scope:&str)->Result<Vec<Value>,crate::storage::StorageError> {
                    let sql = if scope == "null" { sql.to_string() } else {
                        let condition = if sql.contains("UNION ALL") { "title_id IN (SELECT value FROM json_each(?1) UNION SELECT a.app_id FROM apps a JOIN titles t ON a.title_id=t.id WHERE t.title_id IN (SELECT value FROM json_each(?1)))" }
                        else if sql.contains("FROM apps a") { "t.title_id IN (SELECT value FROM json_each(?1))" }
                        else if sql.contains("FROM app_files") { "app_id IN (SELECT a.id FROM apps a JOIN titles t ON a.title_id=t.id WHERE t.title_id IN (SELECT value FROM json_each(?1)))" }
                        else if sql.contains("FROM files") { "id IN (SELECT af.file_id FROM app_files af JOIN apps a ON af.app_id=a.id JOIN titles t ON a.title_id=t.id WHERE t.title_id IN (SELECT value FROM json_each(?1)))" }
                        else { "title_id IN (SELECT value FROM json_each(?1))" };
                        if sql.contains("UNION ALL") { sql.replace(" UNION ALL ", &format!(" WHERE {condition} UNION ALL ")) + &format!(" WHERE {condition}") }
                        else { format!("{sql} WHERE {condition}") }
                    };
                    let mut stmt=conn.prepare(&sql)?;
                    let names=stmt.column_names().iter().map(|s|(*s).to_string()).collect::<Vec<_>>();
                    let rows=stmt.query_map(rusqlite::params_from_iter((scope != "null").then_some(scope)),|r| {
                        let mut value=serde_json::Map::new();
                        for (i,name) in names.iter().enumerate() {
                            let item=match r.get_ref(i)? {

                                rusqlite::types::ValueRef::Integer(n)=>json!(n),
                                rusqlite::types::ValueRef::Real(n)=>json!(n),
                                rusqlite::types::ValueRef::Text(s)=>json!(String::from_utf8_lossy(s)),
                                rusqlite::types::ValueRef::Null | rusqlite::types::ValueRef::Blob(_)=>Value::Null,
                            };value.insert(name.clone(),item);
                        }Ok(Value::Object(value))
                    })?;Ok(rows.collect::<Result<Vec<_>,_>>()?)
                }
                Ok((query(conn,"SELECT a.id,t.title_id AS titleId,a.app_id AS appId,CAST(a.app_version AS INTEGER) AS appVersion,a.app_type AS appType,a.display_version AS displayVersion,a.owned FROM apps a JOIN titles t ON a.title_id=t.id",&scope_json)?,
                    if hydrate_files { query(conn,"SELECT id,download_token AS downloadToken,library_id AS libraryId,download_count AS downloadCount,identification_type AS identificationType,identification_error AS identificationError,identification_attempts AS identificationAttempts,nb_content AS nbContent,organized,signature_valid AS signatureValid,hash_valid AS hashValid,hash_modified AS hashModified,verification_error AS verificationError,verified_at AS verifiedAt,mtime,added_at AS addedAt FROM files",&scope_json)? } else { Vec::new() },
                    query(conn,"SELECT app_id,file_id FROM app_files",&scope_json)?,query(conn,"SELECT title_id,record,'extract' AS source FROM extracted_title_overrides UNION ALL SELECT title_id,record,'custom' AS source FROM title_overrides",&scope_json)?,
                    query(conn,"SELECT title_id AS titleId,have_base AS haveBase,up_to_date AS upToDate,complete FROM titles",&scope_json)?))
            }).await?;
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
            for library in storage.list_libraries().await? {
                data.libraries.push(json!({"id":library.id.to_string(),"path":library.path,"lastScan":library.last_scan.map(|n|n.to_string())}));
            }
            for file in &files {
                let mut value = file_value(file, &data.libraries);
                if let Some(stored) = stored_files.iter().find(|stored| {
                    stored["id"].as_i64() == Some(i64::try_from(file.id).unwrap_or(i64::MAX))
                }) {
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
            for file in &files {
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
            data.titles = state.titledb.records_for_ids(&ids).await;
        }
        for row in title_overrides {
            let id = row["title_id"].as_str().unwrap_or_default();
            if let Ok(Value::Object(record)) =
                serde_json::from_str::<Value>(row["record"].as_str().unwrap_or("{}"))
            {
                if let Some(title) = data.titles.iter_mut().find(|t| t["titleId"] == id) {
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
                    title["titleId"] = id.into();
                    if row["source"] != "extract" {
                        title["source"] = row["source"].clone();
                    }
                    data.titles.push(title);
                }
            }
        }
        let local_media_enabled = state.settings.read().await.local_media.enabled;
        for title in &mut data.titles {
            title["_localMediaEnabled"] = json!(local_media_enabled);
            title["_catalogue"] = json!(true);
        }
        let tracked = if state.storage.is_some() { &stored_titles } else { &data.apps }
            .iter()
            .filter_map(|a| a["titleId"].as_str().map(str::to_string))
            .collect::<BTreeSet<_>>();
        for id in &tracked {
            if id.len() != 16 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                continue;
            }
            if state.storage.is_none() {
                add_known(&mut data.apps, id, id, 0, "BASE");
            }
            if !data.titles.iter().any(|t| t["titleId"] == *id) {
                data.titles.push(json!({"titleId":id,"source":"unrecognized","_catalogue":false}));
            }
            let update = format!("{}800", &id[..13]);
            if let Some(versions) = state.titledb.versions(id).await {
                for version in versions.versions {
                    if state.storage.is_none() {
                        add_known(&mut data.apps, id, &update, version, "UPDATE");
                    }
                }
                for app in data.apps.iter_mut().filter(|a| a["appId"] == update) {
                    if let Some(date) =
                        app["appVersion"].as_u64().and_then(|v| versions.release_dates.get(&v))
                    {
                        app["releaseDate"] = date.clone().into();
                    }
                }
            }
            for dlc in state.titledb.dlc_for_title(id).await {
                if state.storage.is_none() {
                    add_known(&mut data.apps, id, &dlc.title_id, dlc.version.unwrap_or(0), "DLC");
                }
            }
        }
        for app in &mut data.apps {
            app["_fileIds"] = json!(
                links.get(app["id"].as_str().unwrap_or_default()).cloned().unwrap_or_default()
            );
        }
        let prefer_multicontent =
            state.settings.read().await.library.management.deduplication.prefer_multicontent;
        hydrate_downloads(&mut data, prefer_multicontent);
        let mut apps_by_title: std::collections::HashMap<&str, Vec<&Value>> =
            std::collections::HashMap::new();
        for app in &data.apps {
            if let Some(title_id) = app["titleId"].as_str() {
                apps_by_title.entry(title_id).or_default().push(app);
            }
        }
        let stored_by_title: std::collections::HashMap<&str, &Value> =
            stored_titles.iter().filter_map(|t| t["titleId"].as_str().map(|id| (id, t))).collect();
        for title in &mut data.titles {
            let id = title["titleId"].as_str().unwrap_or_default();
            let owned = tracked.contains(id);
            title["ownership"] = stored_by_title.get(id).map_or_else(
                || {
                    if owned {
                        let apps = apps_by_title.get(id).map_or(&[][..], Vec::as_slice);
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
                    } else {
                        Value::Null
                    }
                },
                |stored| json!({"haveBase":stored["haveBase"] == 1,"upToDate":stored["upToDate"] == 1,"complete":stored["complete"] == 1}),
            );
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
                if !title[key].is_null() && !title[key].is_string() {
                    title[key] = title[key].to_string().into();
                }
            }
            for key in ["category", "ratingContent", "regions", "languages", "screenshots", "ids"] {
                if let Some(raw) = title[key].as_str() {
                    title[key] = serde_json::from_str::<Value>(raw)
                        .ok()
                        .filter(Value::is_array)
                        .unwrap_or(Value::Null);
                }
            }
        }
        if let Some(storage) = &state.storage {
            if hydrate_media {
                crate::media::attach_many(storage, &mut data.titles).await?;
            }
        }
        Ok(data)
    }
    pub fn title(&self, id: &Value) -> Value {
        let id = id.as_str().unwrap_or_default().to_ascii_uppercase();
        self.titles.iter().find(|t| t["titleId"] == id).cloned().unwrap_or(Value::Null)
    }
    pub fn stats(&self) -> Value {
        let owned =
            self.titles.iter().filter(|t| t["ownership"]["haveBase"] == true).collect::<Vec<_>>();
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
        json!({"totalFiles":if self.can_admin {self.files.len()}else{0},"totalSize":if self.can_admin {self.files.iter().filter_map(|f|f["size"].as_u64()).sum::<u64>()}else{0},"identifiedFiles":if self.can_admin {self.files.iter().filter(|f|f["identified"]==true).count()}else{0},"unidentifiedFiles":if self.can_admin {self.files.iter().filter(|f|f["identified"]!=true).count()}else{0},"totalTitles":self.titles.iter().filter(|t| t["_catalogue"] != false).count(),"ownedTitles":owned.len(),"completeTitles":owned.iter().filter(|t|t["ownership"]["complete"]==true).count(),"upToDateTitles":owned.iter().filter(|t|t["ownership"]["upToDate"]==true).count(),"totalApps":self.apps.len(),"ownedApps":self.apps.iter().filter(|a|a["owned"]==true).count(),"appsByType":types,"filesByExtension":self.can_admin.then(||buckets(extensions)),"filesByLibrary":self.can_admin.then(||buckets(libraries)),"filesByVerificationStatus":self.can_admin.then_some(verdicts)})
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

pub fn matches(value: &Value, filter: &Value) -> bool {
    let Some(fields) = filter.as_object() else { return true };
    fields.iter().all(|(key, wanted)| {
        if wanted.is_null() {
            return true;
        }
        let actual = if matches!(key.as_str(), "haveBase" | "upToDate" | "complete") {
            value["ownership"].get(key).cloned().unwrap_or(json!(false))
        } else {
            value[key].clone()
        };
        let Some(operators) = wanted.as_object() else { return actual == *wanted };
        operators.iter().all(|(op, wanted)| {
            if wanted.is_null() {
                return true;
            }
            match op.as_str() {
                "eq" => actual == *wanted,
                "contains" => actual
                    .as_str()
                    .zip(wanted.as_str())
                    .is_some_and(|(a, b)| a.to_lowercase().contains(&b.to_lowercase())),
                "in" => {
                    wanted.as_array().is_some_and(|list| list.is_empty() || list.contains(&actual))
                }
                "notIn" => wanted.as_array().is_some_and(|list| !list.contains(&actual)),
                "gte" => actual.as_f64().zip(wanted.as_f64()).is_some_and(|(a, b)| a >= b),
                "lte" => actual.as_f64().zip(wanted.as_f64()).is_some_and(|(a, b)| a <= b),
                "has" => actual.as_array().is_some_and(|list| list.contains(wanted)),
                "hasAny" => wanted.as_array().is_some_and(|wanted| {
                    wanted.is_empty()
                        || actual
                            .as_array()
                            .is_some_and(|list| wanted.iter().any(|v| list.contains(v)))
                }),
                "hasAll" => wanted.as_array().is_some_and(|wanted| {
                    wanted.iter().all(|v| actual.as_array().is_some_and(|list| list.contains(v)))
                }),
                _ => false,
            }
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

#[allow(clippy::too_many_lines)] // Shared filtering and ordering for the public query contract.
pub fn select(
    mut rows: Vec<Value>,
    args: &Value,
    kind: &str,
    data: &GraphData,
    paginate: bool,
) -> Value {
    let grouped = kind == "App" && args["groupByAppId"] == true;
    let mut row_filter = args["filter"].clone();
    if grouped {
        if let Some(fields) = row_filter.as_object_mut() {
            fields.remove("owned");
        }
    }
    rows.retain(|row| {
        let owned =
            if kind == "Title" { !row["ownership"].is_null() } else { row["owned"] == true };
        if kind == "Title" && args["owned"] != true && row["_catalogue"] == false {
            return false;
        }
        if [args["owned"].as_bool(), args["filter"]["owned"].as_bool()]
            .into_iter()
            .flatten()
            .any(|wanted| (!grouped || wanted) && wanted != owned)
        {
            return false;
        }
        if !matches(row, &row_filter) {
            return false;
        }
        let title = if kind == "App" { data.title(&row["titleId"]) } else { row.clone() };
        if let Some(types) = args["appType"].as_array() {
            if !types.is_empty() && !types.contains(&row["appType"]) {
                return false;
            }
        }
        if let Some(wanted) = args["complete"].as_bool() {
            if row["appType"] != "BASE" || (title["ownership"]["complete"] == true) != wanted {
                return false;
            }
        }
        if let Some(wanted) = args["upToDate"].as_bool() {
            let have = if row["appType"] == "BASE" {
                title["ownership"]["upToDate"] == true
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
        if let Some(search) = args["search"].as_str() {
            let own_title = data.title(&row["appId"]);
            let search = search.to_lowercase();
            if ![
                own_title["name"].as_str(),
                title["name"].as_str(),
                row["titleId"].as_str(),
                row["appId"].as_str(),
                row["filename"].as_str(),
            ]
            .into_iter()
            .flatten()
            .any(|text| text.to_lowercase().contains(&search))
            {
                return false;
            }
        }

        true
    });
    if grouped {
        let mut groups = BTreeMap::<String, Value>::new();
        for row in rows {
            let id = row["appId"].as_str().unwrap_or_default().to_string();
            if let Some(current) = groups.get_mut(&id) {
                let owned = current["owned"] == true || row["owned"] == true;
                if row["appVersion"].as_u64() > current["appVersion"].as_u64() {
                    *current = row;
                }
                current["owned"] = json!(owned);
            } else {
                groups.insert(id, row);
            }
        }
        rows = groups
            .into_values()
            .filter(|row| {
                [args["owned"].as_bool(), args["filter"]["owned"].as_bool()]
                    .into_iter()
                    .flatten()
                    .all(|wanted| wanted == (row["owned"] == true))
            })
            .collect();
    }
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
    let sort_value = |row: &Value| {
        if kind == "App" && key == "name" {
            data.title(&row["titleId"])[key].clone()
        } else if kind == "Title" && key == "size" && !row[key].is_null() {
            json!(
                row[key]
                    .as_i64()
                    .unwrap_or_else(|| sqlite_integer(row[key].as_str().unwrap_or_default()))
            )
        } else if key == "id" {
            row[key]
                .as_str()
                .and_then(|id| id.parse::<u64>().ok())
                .map_or_else(|| row[key].clone(), |id| json!(id))
        } else {
            row[key].clone()
        }
    };
    rows.sort_by(|a, b| {
        let av = sort_value(a);
        let bv = sort_value(b);
        let nulls = av.is_null().cmp(&bv.is_null());
        if nulls != std::cmp::Ordering::Equal {
            return nulls;
        }
        let mut order = if let (Some(a), Some(b)) = (av.as_u64(), bv.as_u64()) {
            a.cmp(&b)
        } else if av.is_number() && bv.is_number() {
            av.as_f64().partial_cmp(&bv.as_f64()).unwrap_or(std::cmp::Ordering::Equal)
        } else {
            av.as_str()
                .unwrap_or_default()
                .to_lowercase()
                .cmp(&bv.as_str().unwrap_or_default().to_lowercase())
        };
        if args["orderBy"]["direction"] == "DESC" {
            order = order.reverse();
        }
        order.then_with(|| {
            match (
                (default_key == "id")
                    .then(|| a[default_key].as_str()?.parse::<u64>().ok())
                    .flatten(),
                (default_key == "id")
                    .then(|| b[default_key].as_str()?.parse::<u64>().ok())
                    .flatten(),
            ) {
                (Some(a), Some(b)) => a.cmp(&b),
                _ => a[default_key].to_string().cmp(&b[default_key].to_string()),
            }
        })
    });
    if !paginate {
        return json!(rows);
    }
    let total = rows.len();
    let cap = if kind == "Title" { 500 } else { 1000 };
    let size = usize::try_from(
        args["pageSize"].as_i64().unwrap_or(if kind == "Title" { 50 } else { 100 }).clamp(1, cap),
    )
    .unwrap_or(100);
    let page = usize::try_from(args["page"].as_i64().unwrap_or(1).max(1)).unwrap_or(usize::MAX);
    json!({"total":total,"items":rows.into_iter().skip(page.saturating_sub(1).saturating_mul(size)).take(size).collect::<Vec<_>>()})
}

/// Project installation links without exposing filesystem paths to shop clients.
fn hydrate_downloads(data: &mut GraphData, prefer_multicontent: bool) {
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
            titles: vec![json!({"titleId":"T","releaseDate":"1900"})],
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
            data_dir: dir.path().to_path_buf(),
            titledb_progress_tx: progress,
        };
        let data = GraphData::load(&state, true).await?;
        let title = data.title(&json!("01000000000ab000"));
        assert_eq!(title["ownership"], json!({"haveBase":false,"upToDate":true,"complete":true}));
        assert_eq!(title["source"], "unrecognized");
        assert!(title["name"].is_null());
        assert_eq!(
            select(data.titles.clone(), &json!({"owned":true}), "Title", &data, true)["total"],
            1
        );
        assert_eq!(select(data.titles.clone(), &json!({}), "Title", &data, true)["total"], 0);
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
            let rows = select(data.titles.clone(), &json!({"owned":true}), "Title", &data, false);
            assert_eq!(ids(&rows, "titleId"), vec![json!("01000000000AB000")]);
            assert_eq!(rows[0]["ownership"]["haveBase"], false);
        }
        Ok(())
    }

    #[test]
    fn title_populations_and_stats_distinguish_tracking_from_base_ownership() {
        let data = GraphData {
            titles: vec![
                json!({"titleId":"A","ownership":null}),
                json!({"titleId":"B","ownership":{"haveBase":false,"complete":true,"upToDate":true}}),
                json!({"titleId":"C","ownership":{"haveBase":true,"complete":true,"upToDate":true}}),
                json!({"titleId":"D","_catalogue":false,"ownership":{"haveBase":false,"complete":false,"upToDate":false}}),
            ],
            ..GraphData::default()
        };
        for (args, expected) in [
            (json!({}), vec!["A", "B", "C"]),
            (json!({"owned":true}), vec!["B", "C", "D"]),
            (json!({"owned":false}), vec!["A"]),
            (json!({"owned":true,"filter":{"haveBase":false}}), vec!["B", "D"]),
        ] {
            let rows = select(data.titles.clone(), &args, "Title", &data, false);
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
