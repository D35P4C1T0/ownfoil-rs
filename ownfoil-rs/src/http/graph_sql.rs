//! Parameterized native app catalog queries with page-scoped relationship hydration.
use super::{AppState, GraphData};
use rusqlite::types::Value as SqlValue;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, sync::LazyLock};

// A process-local generation fence forces a rebuild after restart, even if the
// persisted provider's generation number happens to equal the new instance's.
static PROVIDERS: LazyLock<tokio::sync::Mutex<BTreeMap<PathBuf, (usize, u64)>>> =
    LazyLock::new(|| tokio::sync::Mutex::new(BTreeMap::new()));

async fn sync_provider(state: &AppState) -> anyhow::Result<()> {
    let storage = state.storage.as_ref().ok_or_else(|| anyhow::anyhow!("Storage unavailable"))?;
    let mut generations = PROVIDERS.lock().await;
    let generation = state.titledb.base_generation();
    let cache_key = (state.titledb.cache_identity(), generation);
    if generations.get(storage.path()) == Some(&cache_key) {
        return Ok(());
    }
    let fingerprint = format!("v2:{}", state.titledb.provider_fingerprint().await);
    let persisted = storage
        .with_connection(|conn| {
            use rusqlite::OptionalExtension;
            Ok(conn
                .query_row(
                    "SELECT generation FROM graph_provider_state WHERE singleton = 1",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .optional()?)
        })
        .await?;
    if persisted.as_deref() == Some(fingerprint.as_str()) {
        generations.insert(storage.path().to_path_buf(), cache_key);
        drop(generations);
        return Ok(());
    }
    let (names, dates) = state.titledb.provider_sync_data().await;
    storage
        .with_connection(move |conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute("DELETE FROM graph_provider_metadata", [])?;
            tx.execute("DELETE FROM graph_app_dates", [])?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO graph_provider_metadata(title_id,record,name_lower) VALUES (?1,?2,?3)",
                )?;
                for (id, name) in names {
                    let name_lower = if name.is_ascii() {
                        name.to_ascii_lowercase()
                    } else {
                        name.to_lowercase()
                    };
                    let record = serde_json::json!({ "name": name }).to_string();
                    stmt.execute(rusqlite::params![id, record, name_lower])?;
                }
                let mut stmt = tx.prepare(
                    "INSERT OR REPLACE INTO graph_app_dates(app_id,app_version,release_date) VALUES (?1,?2,?3)",
                )?;
                for (app, version, date) in dates {
                    stmt.execute(rusqlite::params![app, version, date])?;
                }
            }
            tx.execute(
                "INSERT OR REPLACE INTO graph_provider_state(singleton,generation) VALUES (1,?1)",
                [fingerprint],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await?;
    generations.insert(storage.path().to_path_buf(), cache_key);
    drop(generations);
    Ok(())
}
fn bind(values: &mut Vec<SqlValue>, value: &Value) -> String {
    values.push(match value {
        Value::Bool(v) => SqlValue::Integer(i64::from(*v)),
        Value::Number(v) => SqlValue::Integer(v.as_i64().unwrap_or(i64::MAX)),
        _ => SqlValue::Text(value.as_str().unwrap_or_default().to_string()),
    });
    format!("?{}", values.len())
}
fn predicate(column: &str, wanted: &Value, values: &mut Vec<SqlValue>) -> Vec<String> {
    if wanted.is_null() {
        return Vec::new();
    }
    let Some(operators) = wanted.as_object() else {
        return vec![format!("{column}={}", bind(values, wanted))];
    };
    operators
        .iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(op, value)| match op.as_str() {
            "eq" => format!("{column}={}", bind(values, value)),
            "gte" => format!("{column}>={}", bind(values, value)),
            "lte" => format!("{column}<={}", bind(values, value)),
            "contains" => {
                let lowered = value.as_str().unwrap_or_default().to_lowercase();
                values.push(SqlValue::Text(lowered));
                format!("instr(unicode_lower({column}),?{})>0", values.len())
            }
            "in" | "notIn" => {
                let items = value.as_array().cloned().unwrap_or_default();
                if items.is_empty() {
                    return "1".to_string();
                }
                let params = items.iter().map(|v| bind(values, v)).collect::<Vec<_>>().join(",");
                format!("{column} {} ({params})", if op == "in" { "IN" } else { "NOT IN" })
            }
            _ => "0".to_string(),
        })
        .collect()
}
fn build_lower_name_expr(
    p: &str,
    c: &str,
    e: &str,
    has_custom: bool,
    has_extracted: bool,
) -> String {
    if !has_custom && !has_extracted {
        return format!("{p}.name_lower");
    }
    let mut parts = Vec::with_capacity(3);
    if has_custom {
        parts.push(format!("unicode_lower(json_extract({c}.record,'$.name'))"));
    }
    parts.push(format!("{p}.name_lower"));
    if has_extracted {
        parts.push(format!("unicode_lower(json_extract({e}.record,'$.name'))"));
    }
    format!("coalesce({})", parts.join(","))
}

fn table_has_rows(conn: &rusqlite::Connection, sql: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached(sql)?.query_row([], |r| r.get::<_, bool>(0))
}

impl GraphData {
    #[allow(clippy::too_many_lines)] // Keep SQL selection and its page projection together.
    pub async fn app_page(
        state: &AppState,
        can_admin: bool,
        args: &Value,
    ) -> anyhow::Result<Value> {
        sync_provider(state).await?;
        let storage =
            state.storage.as_ref().ok_or_else(|| anyhow::anyhow!("Storage unavailable"))?;
        let grouped = args["groupByAppId"] == true;
        let mut conditions = Vec::new();
        let mut values = Vec::new();
        let mut owned_forced_true = false;
        let mut owned_forced_false = false;
        let mut require_group_unowned = false;
        for wanted in
            [args["owned"].as_bool(), args["filter"]["owned"].as_bool()].into_iter().flatten()
        {
            if grouped && !wanted {
                require_group_unowned = true;
            } else {
                conditions.push(format!("a.owned={}", bind(&mut values, &json!(wanted))));
                if wanted {
                    owned_forced_true = true;
                } else {
                    owned_forced_false = true;
                }
            }
        }
        let mut need_titles_for_where = false;
        for (key, column, uses_title) in [
            ("titleId", "t.title_id", true),
            ("appId", "a.app_id", false),
            ("appVersion", "CAST(a.app_version AS INTEGER)", false),
            ("appType", "upper(a.app_type)", false),
        ] {
            let preds = predicate(column, &args["filter"][key], &mut values);
            if !preds.is_empty() {
                if uses_title {
                    need_titles_for_where = true;
                }
                conditions.extend(preds);
            }
        }
        if args["appType"].as_array().is_some_and(|v| !v.is_empty()) {
            conditions.extend(predicate(
                "upper(a.app_type)",
                &json!({"in":args["appType"]}),
                &mut values,
            ));
        }
        if let Some(wanted) = args["complete"].as_bool() {
            need_titles_for_where = true;
            conditions.push(format!(
                "upper(a.app_type)='BASE' AND t.complete={}",
                bind(&mut values, &json!(wanted))
            ));
        }
        if let Some(wanted) = args["upToDate"].as_bool() {
            need_titles_for_where = true;
            conditions.push(format!(
                "(CASE WHEN upper(a.app_type)='BASE' THEN t.up_to_date ELSE EXISTS(SELECT 1 FROM apps v WHERE v.app_id=a.app_id AND v.owned=1 AND CAST(v.app_version AS INTEGER)=(SELECT MAX(CAST(w.app_version AS INTEGER)) FROM apps w WHERE w.app_id=a.app_id)) END)={}",
                bind(&mut values, &json!(wanted))
            ));
        }
        let search_param = args["search"].as_str().map(|search| {
            need_titles_for_where = true;
            values.push(SqlValue::Text(search.to_lowercase()));
            format!("?{}", values.len())
        });
        if let Some(id) = args["_id"].as_str() {
            conditions.push(format!("a.id={}", bind(&mut values, &json!(id))));
        }
        let order_field = args["orderBy"]["field"].as_str().unwrap_or("ID").to_owned();
        let direction = if args["orderBy"]["direction"] == "DESC" { "DESC" } else { "ASC" };
        let has_search = search_param.is_some();
        let need_title_name = order_field == "NAME" || has_search;
        let need_release_date = order_field == "RELEASE_DATE";
        let need_added_at = order_field == "ADDED_AT";
        let want_items = args["_wantItems"] != false;
        let size = args["pageSize"].as_i64().unwrap_or(100).clamp(1, 1000);
        let page = args["page"].as_i64().unwrap_or(1).max(1);
        let offset = page.saturating_sub(1).saturating_mul(size);

        let rows = storage
            .with_connection(move |conn| {
                let has_custom = (need_title_name || has_search)
                    && table_has_rows(conn, "SELECT EXISTS(SELECT 1 FROM title_overrides)")?;
                let has_extracted = (need_title_name || has_search)
                    && table_has_rows(
                        conn,
                        "SELECT EXISTS(SELECT 1 FROM extracted_title_overrides)",
                    )?;
                let has_dates = need_release_date
                    && table_has_rows(conn, "SELECT EXISTS(SELECT 1 FROM graph_app_dates)")?;

                let name_lower_expr = if need_title_name {
                    build_lower_name_expr("p", "c", "e", has_custom, has_extracted)
                } else {
                    String::new()
                };
                if let Some(param) = search_param {
                    let app_name_lower_expr =
                        build_lower_name_expr("ap", "ac", "ae", has_custom, has_extracted);
                    conditions.push(format!(
                        "(instr(coalesce({name_lower_expr},''),{param})>0 OR instr(coalesce({app_name_lower_expr},''),{param})>0 OR instr(unicode_lower(t.title_id),{param})>0 OR instr(unicode_lower(a.app_id),{param})>0)"
                    ));
                }
                let where_sql =
                    if conditions.is_empty() { "1".to_owned() } else { conditions.join(" AND ") };

                let mut where_joins = String::new();
                if need_titles_for_where {
                    where_joins.push_str(" JOIN titles t ON a.title_id=t.id");
                }
                if has_search {
                    where_joins.push_str(
                        " LEFT JOIN graph_provider_metadata p ON p.title_id=t.title_id",
                    );
                    if has_custom {
                        where_joins.push_str(" LEFT JOIN title_overrides c ON c.title_id=t.title_id");
                    }
                    if has_extracted {
                        where_joins.push_str(
                            " LEFT JOIN extracted_title_overrides e ON e.title_id=t.title_id",
                        );
                    }
                    where_joins.push_str(
                        " LEFT JOIN graph_provider_metadata ap ON ap.title_id=a.app_id",
                    );
                    if has_custom {
                        where_joins
                            .push_str(" LEFT JOIN title_overrides ac ON ac.title_id=a.app_id");
                    }
                    if has_extracted {
                        where_joins.push_str(
                            " LEFT JOIN extracted_title_overrides ae ON ae.title_id=a.app_id",
                        );
                    }
                }

                let page_rows = if want_items {
                    let mut page_joins = where_joins.clone();
                    let has_titles_in_page = need_titles_for_where || need_title_name;
                    if need_title_name && !need_titles_for_where {
                        page_joins.push_str(" JOIN titles t ON a.title_id=t.id");
                    }
                    if need_title_name && !has_search {
                        page_joins.push_str(
                            " LEFT JOIN graph_provider_metadata p ON p.title_id=t.title_id",
                        );
                        if has_custom {
                            page_joins
                                .push_str(" LEFT JOIN title_overrides c ON c.title_id=t.title_id");
                        }
                        if has_extracted {
                            page_joins.push_str(
                                " LEFT JOIN extracted_title_overrides e ON e.title_id=t.title_id",
                            );
                        }
                    }
                    if has_dates {
                        page_joins.push_str(
                            " LEFT JOIN graph_app_dates d ON d.app_id=a.app_id AND d.app_version=a.app_version",
                        );
                    }

                    let default_col = if grouped { "app_id" } else { "id" };
                    let (sort_select, sort_pass, order_clause, outer_order_clause) =
                        match order_field.as_str() {
                            "NAME" => (
                                format!(",{name_lower_expr} AS sort_key"),
                                ",sort_key",
                                format!("(sort_key IS NULL),sort_key {direction},{default_col} ASC"),
                                format!(
                                    "(p.sort_key IS NULL),p.sort_key {direction},p.{default_col} ASC"
                                ),
                            ),
                            "VERSION" => (
                                String::new(),
                                "",
                                format!("(version IS NULL),version {direction},{default_col} ASC"),
                                format!(
                                    "(p.version IS NULL),p.version {direction},p.{default_col} ASC"
                                ),
                            ),
                            "RELEASE_DATE" if has_dates => (
                                ",d.release_date AS sort_key".to_owned(),
                                ",sort_key",
                                format!("(sort_key IS NULL),sort_key {direction},{default_col} ASC"),
                                format!(
                                    "(p.sort_key IS NULL),p.sort_key {direction},p.{default_col} ASC"
                                ),
                            ),
                            "RELEASE_DATE" => (
                                String::new(),
                                "",
                                format!("{default_col} ASC"),
                                format!("p.{default_col} ASC"),
                            ),
                            "ADDED_AT" if need_added_at => (
                                ",(SELECT MAX(f.added_at) FROM app_files af JOIN files f ON af.file_id=f.id WHERE af.app_id=a.id) AS sort_key".to_owned(),
                                ",sort_key",
                                format!("(sort_key IS NULL),sort_key {direction},{default_col} ASC"),
                                format!(
                                    "(p.sort_key IS NULL),p.sort_key {direction},p.{default_col} ASC"
                                ),
                            ),
                            _ => (
                                String::new(),
                                "",
                                format!("{default_col} {direction}"),
                                format!("p.{default_col} {direction}"),
                            ),
                        };

                    let limit_p = values.len() + 1;
                    let offset_p = values.len() + 2;
                    let title_col = if has_titles_in_page {
                        "t.title_id"
                    } else {
                        "a.title_id AS title_rowid"
                    };
                    let inner = if grouped {
                        let group_owned =
                            if owned_forced_true && !owned_forced_false && !require_group_unowned {
                                "1"
                            } else {
                                "(SUM(a.owned)>0)"
                            };
                        let having =
                            if require_group_unowned { " HAVING SUM(a.owned)=0" } else { "" };
                        format!(
                            "SELECT a.id,{title_col},a.app_id,{group_owned} AS group_owned,\
                             MAX(CAST(a.app_version AS INTEGER)) AS version{sort_select} \
                             FROM apps a{page_joins} WHERE {where_sql} GROUP BY a.app_id{having}"
                        )
                    } else {
                        format!(
                            "SELECT a.id,{title_col},a.app_id,a.owned AS group_owned,\
                             CAST(a.app_version AS INTEGER) AS version{sort_select} \
                             FROM apps a{page_joins} WHERE {where_sql}"
                        )
                    };

                    let page_sql = if has_titles_in_page {
                        format!(
                            "SELECT id,title_id,group_owned FROM ({inner}) \
                             ORDER BY {order_clause} LIMIT ?{limit_p} OFFSET ?{offset_p}"
                        )
                    } else {
                        format!(
                            "SELECT p.id,t.title_id,p.group_owned FROM (\
                             SELECT id,title_rowid,app_id,group_owned,version{sort_pass} FROM ({inner}) \
                             ORDER BY {order_clause} LIMIT ?{limit_p} OFFSET ?{offset_p}\
                             ) p JOIN titles t ON p.title_rowid=t.id ORDER BY {outer_order_clause}"
                        )
                    };

                    let mut page_values = values.clone();
                    page_values.push(SqlValue::Integer(size));
                    page_values.push(SqlValue::Integer(offset));
                    let mut stmt = conn.prepare_cached(&page_sql)?;
                    let mapped = stmt
                        .query_map(rusqlite::params_from_iter(&page_values), |r| {
                            Ok((
                                r.get::<_, i64>(0)?.to_string(),
                                r.get::<_, String>(1)?,
                                r.get::<_, bool>(2)?,
                            ))
                        })?
                        .collect::<Result<Vec<_>, _>>()?;
                    mapped
                } else {
                    Vec::new()
                };

                let total: i64 =
                    if want_items && offset == 0 && i64::try_from(page_rows.len()).unwrap_or(size) < size {
                        i64::try_from(page_rows.len()).unwrap_or(0)
                    } else {
                        let count_sql = if !grouped {
                            format!("SELECT COUNT(*) FROM apps a{where_joins} WHERE {where_sql}")
                        } else if !require_group_unowned {
                            format!(
                                "SELECT COUNT(DISTINCT a.app_id) FROM apps a{where_joins} WHERE {where_sql}"
                            )
                        } else {
                            format!(
                                "SELECT COUNT(*) FROM (SELECT 1 FROM apps a{where_joins} WHERE {where_sql} GROUP BY a.app_id HAVING SUM(a.owned)=0)"
                            )
                        };
                        conn.prepare_cached(&count_sql)?
                            .query_row(rusqlite::params_from_iter(&values), |r| r.get(0))?
                    };

                Ok((total, page_rows))
            })
            .await?;
        let ids = rows
            .1
            .iter()
            .map(|(_, title, _)| title.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        if args["_wantItems"] == false {
            return Ok(json!({"total":rows.0,"items":[]}));
        }
        let want_files = (can_admin && args["_wantFiles"].as_bool().unwrap_or(true))
            || args["_wantDownloads"].as_bool().unwrap_or(true);
        let want_title = args["_wantTitle"].as_bool().unwrap_or(true);
        let want_titledb = args["_wantTitledb"].as_bool().unwrap_or(true);
        let want_versions = args["_wantVersions"].as_bool().unwrap_or(true);
        let mut data = Self::load_scoped(
            state,
            can_admin,
            true,
            Some(ids),
            want_files,
            args["_wantMedia"].as_bool().unwrap_or(true),
        )
        .await?;
        let mut apps_by_id: std::collections::HashMap<String, Value> =
            std::collections::HashMap::with_capacity(data.apps.len());
        let mut apps_by_app_id: std::collections::HashMap<String, Vec<Value>> =
            std::collections::HashMap::new();
        let mut apps_by_file_id: std::collections::HashMap<String, Vec<Value>> =
            std::collections::HashMap::new();
        if want_versions {
            for app in &data.apps {
                if let Some(app_id) = app["appId"].as_str() {
                    apps_by_app_id.entry(app_id.to_owned()).or_default().push(json!({
                        "version": app["appVersion"],
                        "owned": app["owned"],
                        "releaseDate": app["releaseDate"],
                        "displayVersion": app["displayVersion"],
                    }));
                }
            }
        }
        if want_files {
            for app in &data.apps {
                if let Some(file_ids) = app["_fileIds"].as_array() {
                    for fid in file_ids {
                        if let Some(fid_str) = fid.as_str() {
                            apps_by_file_id
                                .entry(fid_str.to_owned())
                                .or_default()
                                .push(app.clone());
                        }
                    }
                }
            }
        }
        let files_by_id: std::collections::HashMap<String, Value> = if want_files {
            std::mem::take(&mut data.files)
                .into_iter()
                .filter_map(|f| {
                    let id = f["id"].as_str()?.to_owned();
                    Some((id, f))
                })
                .collect()
        } else {
            std::collections::HashMap::new()
        };
        for app in std::mem::take(&mut data.apps) {
            if let Some(id) = app["id"].as_str() {
                apps_by_id.insert(id.to_owned(), app);
            }
        }
        let media_catalog = data.media.take();
        let attach_media_and_shallow = |mut v: Value| {
            if let Some((slots_by_title, assets)) = &media_catalog {
                let tid = v
                    .get("titleId")
                    .and_then(Value::as_str)
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_default();
                crate::media::apply_media(&mut v, slots_by_title.get(&tid).cloned(), assets);
            }
            if let Some(obj) = v.as_object_mut() {
                obj.insert("_shallow".to_owned(), Value::Bool(true));
            }
            v
        };
        let can_take_titledb = grouped && !want_title;
        let items = rows
            .1
            .into_iter()
            .filter_map(|(id, _, owned)| {
                let mut app = apps_by_id.remove(&id)?;
                app["owned"] = json!(owned);
                if want_title {
                    app["_title"] = attach_media_and_shallow(data.title(&app["titleId"]));
                }
                if want_titledb {
                    let tdb = if can_take_titledb {
                        data.take_title(&app["appId"])
                    } else {
                        data.title(&app["appId"])
                    };
                    app["_titledb"] = attach_media_and_shallow(tdb);
                }
                if want_versions {
                    let version_id = if app["appType"] == "BASE" {
                        format!(
                            "{}800",
                            app["titleId"]
                                .as_str()
                                .unwrap_or_default()
                                .get(..13)
                                .unwrap_or_default()
                        )
                    } else {
                        app["appId"].as_str().unwrap_or_default().to_string()
                    };
                    app["_versions"] =
                        json!(apps_by_app_id.get(&version_id).cloned().unwrap_or_default());
                }
                if want_files {
                    app["_files"] = json!(
                        app["_fileIds"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|fid| fid.as_str().and_then(|s| files_by_id.get(s)))
                            .cloned()
                            .map(|mut file| {
                                let fid = file["id"].as_str().unwrap_or_default();
                                file["_apps"] =
                                    json!(apps_by_file_id.get(fid).cloned().unwrap_or_default());
                                file
                            })
                            .collect::<Vec<_>>()
                    );
                }
                Some(app)
            })
            .collect::<Vec<_>>();
        let page = json!({"total":rows.0,"items":items});
        #[cfg(test)]
        let page = {
            let mut page = page;
            page["_hydratedCounts"] = json!({
                "titles": data.titles.len(),
                "apps": apps_by_id.len() + items.len(),
                "files": files_by_id.len(),
            });
            page
        };
        Ok(page)
    }
}
